use std::cell::{Cell, Ref, RefCell, RefMut};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};

use doria_unicode::{CaseMapping, PadSide, StringError, TrimMode};

use crate::diagnostics::{
    ColorChoice, Diagnostic, DiagnosticFormat, DiagnosticSource, RenderOptions, RuntimeFact,
    RuntimeFactValue, RuntimeOutcomeDetails, RuntimeOutcomeFrame, RuntimeOutcomeOrigin,
    TerminationBehavior,
};
use crate::mir;
use crate::numeric::{FloatType, FloatValue, IntegerPanic, IntegerType, IntegerValue};
use crate::source::Span;

mod byte_region;
mod c_value;
mod child_process;
mod companion_host;
mod file_stream;
mod foreign_aggregate;
mod host;
mod inline_value;
mod readiness_set;
mod standard_stream;
mod terminal;
use byte_region::ByteRegionValue;
pub use host::{serve_host, set_host_executable, HOST_COMMAND};
pub use terminal::MirTerminal;
mod transfer_group;
mod transfer_plan;

type SharedString = Rc<str>;
type SharedControl = Rc<RefCell<SharedControlValue>>;
type WritableSharedControl = Rc<RefCell<WritableSharedControlValue>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ClosureEnvironmentHandle {
    id: usize,
    layout: mir::ClosureEnvironmentLayoutId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InterpreterPlace {
    storage: InterpreterPlaceStorage,
    ty: mir::Type,
    payload_projection: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PayloadProjection {
    parent: Option<usize>,
    ty: mir::PayloadEnumType,
    case: crate::enums::EnumCaseId,
    field: usize,
}

/// What holds a standard device against other access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StandardClaim {
    /// The transfer group with this identity has a pending transfer on it.
    Group(usize),
    /// Raw mode owns standard input until it is left.
    RawMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterpreterPlaceStorage {
    Static(mir::StaticId),
    // An absent readonly borrowed result has no addressable source slot.
    Absent(mir::Type),
    ReadinessSource {
        source: readiness_set::Source,
        class: crate::class_layout::ClassId,
    },
    ReadinessMember {
        set: usize,
        registration: u64,
        ty: mir::Type,
    },
    /// An object a runtime owner keeps for its whole life: a child's pipe.
    RuntimeObject {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    CollectionElement(CollectionElementPlace),
    ObjectProperty {
        object: usize,
        property: crate::class_layout::PropertyId,
    },
    FrameLocal {
        frame: u64,
        local: mir::LocalId,
    },
    EnvironmentField {
        environment: ClosureEnvironmentHandle,
        field: mir::ClosureEnvironmentFieldId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FunctionValue {
    function_type: mir::FunctionTypeId,
    descriptor: mir::ClosureDescriptorId,
    environment: Option<ClosureEnvironmentHandle>,
    owns_environment: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClosureEnvironmentFieldValue {
    Borrowed {
        place: InterpreterPlace,
        writable: bool,
    },
    Owned(Option<LocalValue>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClosureEnvironmentValue {
    layout: mir::ClosureEnvironmentLayoutId,
    fields: Vec<ClosureEnvironmentFieldValue>,
    released: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SharedAccessConflict {
    ReadonlyThenWritable,
    WritableThenReadonly,
    WritableThenWritable,
}

impl SharedAccessConflict {
    const fn reason(self) -> &'static str {
        match self {
            Self::ReadonlyThenWritable => {
                doria_diagnostic_catalogue::READONLY_THEN_WRITABLE_CONFLICT
            }
            Self::WritableThenReadonly => {
                doria_diagnostic_catalogue::WRITABLE_THEN_READONLY_CONFLICT
            }
            Self::WritableThenWritable => {
                doria_diagnostic_catalogue::WRITABLE_THEN_WRITABLE_CONFLICT
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SharedControlValue {
    strong: usize,
    weak: usize,
    payload: Option<LocalValue>,
}

#[derive(Debug, PartialEq, Eq)]
struct WritableSharedControlValue {
    strong: usize,
    weak: usize,
    payload: Option<LocalValue>,
    readonly_accesses: usize,
    writable_access_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpreterOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_status: i32,
    /// The panic the interpreter reported. `None` when the program ended
    /// outside the interpreter: C code ended the process, or the shared
    /// runtime reported a panic raised on a thread other than the one
    /// running Doria code, as native code does (P1706); the runtime's
    /// report is then in `stderr`.
    pub runtime_diagnostic: Option<Diagnostic>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InterpreterLimits {
    pub max_executed_blocks: Option<usize>,
    pub max_call_frames: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InterpreterError {
    pub message: String,
    #[serde(deserialize_with = "crate::diagnostics::deserialize_optional_catalogued_code")]
    runtime_panic: Option<crate::diagnostics::CatalogueCode>,
    /// The structured diagnostics of a failure to build what the program
    /// runs with, such as its native companion library.
    pub diagnostics: Vec<Diagnostic>,
}

impl InterpreterError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            runtime_panic: None,
            diagnostics: Vec::new(),
        }
    }

    fn runtime_panic(code: &'static str) -> Self {
        Self {
            message: code.to_string(),
            runtime_panic: Some(code),
            diagnostics: Vec::new(),
        }
    }
}

fn register_shared_access(
    control: &WritableSharedControl,
    writable: bool,
) -> Result<Option<SharedAccessConflict>, InterpreterError> {
    let mut state = control.borrow_mut();
    if writable {
        if state.readonly_accesses != 0 {
            return Ok(Some(SharedAccessConflict::ReadonlyThenWritable));
        }
        if state.writable_access_active {
            return Ok(Some(SharedAccessConflict::WritableThenWritable));
        }
        state.strong = state
            .strong
            .checked_add(1)
            .ok_or_else(|| InterpreterError::new("writable shared-reference count overflow"))?;
        state.writable_access_active = true;
    } else {
        if state.writable_access_active {
            return Ok(Some(SharedAccessConflict::WritableThenReadonly));
        }
        let next_readonly = state
            .readonly_accesses
            .checked_add(1)
            .ok_or_else(|| InterpreterError::new("readonly shared-access count overflow"))?;
        let next_strong = state
            .strong
            .checked_add(1)
            .ok_or_else(|| InterpreterError::new("writable shared-reference count overflow"))?;
        state.readonly_accesses = next_readonly;
        state.strong = next_strong;
    }
    Ok(None)
}

impl fmt::Display for InterpreterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for InterpreterError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FunctionOutcome {
    Value(LocalValue),
    Void,
    CheckedError(InterfaceCarrier),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InterfaceCarrier {
    object: usize,
    vtable: mir::InterfaceVtableId,
}

enum CheckedIoResult {
    Success(Option<LocalValue>),
    Error(InterfaceCarrier),
    RuntimePanic(RuntimePanicEvent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalValue {
    ByteRegion(ByteRegionValue),
    Scalar(mir::ScalarValue),
    String(SharedString),
    Mixed(MixedValue),
    NullableScalar {
        ty: mir::ScalarType,
        value: Option<mir::ScalarValue>,
    },
    NullableString(Option<SharedString>),
    NullableMixed(Option<MixedValue>),
    Error(InterfaceCarrier),
    NullableError {
        interface: mir::InterfaceTypeId,
        value: Option<InterfaceCarrier>,
    },
    Class {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    NullableClass {
        object: Option<usize>,
        class: crate::class_layout::ClassId,
    },
    SharedReference {
        control: SharedControl,
        class: mir::SharedPayload,
    },
    WeakReference {
        control: SharedControl,
        class: mir::SharedPayload,
    },
    NullableSharedReference {
        control: Option<SharedControl>,
        class: mir::SharedPayload,
    },
    NullableWeakReference {
        control: Option<SharedControl>,
        class: mir::SharedPayload,
    },
    WritableSharedReference {
        control: WritableSharedControl,
        payload: mir::SharedPayload,
    },
    WritableWeakReference {
        control: WritableSharedControl,
        payload: mir::SharedPayload,
    },
    NullableWritableSharedReference {
        control: Option<WritableSharedControl>,
        payload: mir::SharedPayload,
    },
    NullableWritableWeakReference {
        control: Option<WritableSharedControl>,
        payload: mir::SharedPayload,
    },
    SharedReferenceAccess {
        control: WritableSharedControl,
        payload: mir::SharedPayload,
        writable: bool,
    },
    NullableSharedReferenceAccess {
        control: Option<WritableSharedControl>,
        payload: mir::SharedPayload,
        writable: bool,
    },
    Collection(CollectionValue),
    PayloadEnum(PayloadEnumValue),
    NullablePayloadEnum {
        ty: mir::PayloadEnumType,
        value: Option<PayloadEnumValue>,
    },
    ForeignAggregate(c_value::ForeignAggregateValue),
    NullableForeignAggregate {
        ty: mir::ForeignAggregateType,
        value: Option<c_value::ForeignAggregateValue>,
    },
    Function(FunctionValue),
    NullableFunction {
        function_type: mir::FunctionTypeId,
        value: Option<FunctionValue>,
    },
    ClosureEnvironment(Option<ClosureEnvironmentHandle>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PayloadEnumValue {
    ty: mir::PayloadEnumType,
    case: crate::enums::EnumCaseId,
    fields: Vec<LocalValue>,
    moved_fields: Vec<bool>,
}

#[derive(Debug, Clone)]
enum OwnedDrop {
    Class {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    Shared(SharedControl),
    Weak(SharedControl),
    WritableShared(WritableSharedControl),
    WritableWeak(WritableSharedControl),
    SharedAccess {
        control: WritableSharedControl,
        writable: bool,
    },
    Error(InterfaceCarrier),
    Function(FunctionValue),
    CollectionView(usize),
    Inline(crate::inline_value::InlineValue),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WritableDropKind {
    Strong,
    Weak,
    Access,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EvaluationValue {
    ByteRegion(ByteRegionValue),
    Scalar(mir::ScalarValue),
    String(SharedString),
    Mixed(MixedValue),
    NullableScalar {
        ty: mir::ScalarType,
        value: Option<mir::ScalarValue>,
    },
    NullableString(Option<SharedString>),
    NullableMixed(Option<MixedValue>),
    Error(InterfaceCarrier),
    NullableError {
        interface: mir::InterfaceTypeId,
        value: Option<InterfaceCarrier>,
    },
    Class {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    NullableClass {
        object: Option<usize>,
        class: crate::class_layout::ClassId,
    },
    SharedReference {
        control: SharedControl,
        class: mir::SharedPayload,
    },
    WeakReference {
        control: SharedControl,
        class: mir::SharedPayload,
    },
    NullableSharedReference {
        control: Option<SharedControl>,
        class: mir::SharedPayload,
    },
    NullableWeakReference {
        control: Option<SharedControl>,
        class: mir::SharedPayload,
    },
    WritableSharedReference {
        control: WritableSharedControl,
        payload: mir::SharedPayload,
    },
    WritableWeakReference {
        control: WritableSharedControl,
        payload: mir::SharedPayload,
    },
    NullableWritableSharedReference {
        control: Option<WritableSharedControl>,
        payload: mir::SharedPayload,
    },
    NullableWritableWeakReference {
        control: Option<WritableSharedControl>,
        payload: mir::SharedPayload,
    },
    SharedReferenceAccess {
        control: WritableSharedControl,
        payload: mir::SharedPayload,
        writable: bool,
    },
    NullableSharedReferenceAccess {
        control: Option<WritableSharedControl>,
        payload: mir::SharedPayload,
        writable: bool,
    },
    Collection(CollectionValue),
    PayloadEnum(PayloadEnumValue),
    NullablePayloadEnum {
        ty: mir::PayloadEnumType,
        value: Option<PayloadEnumValue>,
    },
    ForeignAggregate(c_value::ForeignAggregateValue),
    NullableForeignAggregate {
        ty: mir::ForeignAggregateType,
        value: Option<c_value::ForeignAggregateValue>,
    },
    Function(FunctionValue),
    NullableFunction {
        function_type: mir::FunctionTypeId,
        value: Option<FunctionValue>,
    },
    ClosureEnvironment(Option<ClosureEnvironmentHandle>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MixedValue {
    Null,
    /// A scalar with the exact tag it was boxed with, which names a
    /// pointer's checked type as the native box does.
    Scalar {
        value: mir::ScalarValue,
        tag: mir::MixedTag,
    },
    String(SharedString),
    Class {
        object: usize,
        class: crate::class_layout::ClassId,
        owner: Rc<Cell<usize>>,
        payload_owned: bool,
    },
    PayloadEnum {
        value: Box<PayloadEnumValue>,
        owner: Rc<Cell<usize>>,
        payload_owned: bool,
    },
    Interface {
        value: InterfaceCarrier,
        interface: mir::InterfaceTypeId,
        owner: Rc<Cell<usize>>,
        payload_owned: bool,
    },
    Function {
        value: FunctionValue,
        owner: Rc<Cell<usize>>,
        payload_owned: bool,
    },
    /// A copy of a foreign struct or union, which is Copy.
    ForeignAggregate(c_value::ForeignAggregateValue),
}

impl MixedValue {
    fn tag(&self) -> Option<mir::MixedTag> {
        match self {
            Self::Null => None,
            Self::Scalar { tag, .. } => Some(*tag),
            Self::String(_) => Some(mir::MixedTag::String),
            Self::Class { class, .. } => Some(mir::MixedTag::Class(*class)),
            Self::PayloadEnum { value, .. } => Some(mir::MixedTag::PayloadEnum(value.ty)),
            Self::Interface { interface, .. } => Some(mir::MixedTag::Interface(*interface)),
            Self::Function { value, .. } => Some(mir::MixedTag::Function(value.function_type)),
            Self::ForeignAggregate(value) => Some(mir::MixedTag::ForeignAggregate(value.ty)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CollectionValue {
    ty: mir::CollectionTypeId,
    entries: SharedCollectionEntries,
    core_hashes: Rc<RefCell<Vec<u64>>>,
    nullable: bool,
    present: bool,
}

type CollectionEntries = Vec<(Option<LocalValue>, LocalValue)>;
type SharedCollectionEntries = Rc<RefCell<CollectionEntries>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CollectionElementPlace {
    collection: usize,
    generation: u64,
    index: usize,
    ty: mir::Type,
}

struct BorrowedCollection {
    generation: u64,
    entries: Weak<RefCell<CollectionEntries>>,
}

impl CollectionValue {
    fn new(ty: mir::CollectionTypeId, entries: CollectionEntries) -> Self {
        Self {
            ty,
            entries: Rc::new(RefCell::new(entries)),
            core_hashes: Rc::new(RefCell::new(Vec::new())),
            nullable: false,
            present: true,
        }
    }

    fn nullable(ty: mir::CollectionTypeId, value: Option<Self>) -> Self {
        value.map_or_else(
            || Self {
                ty,
                entries: Rc::new(RefCell::new(Vec::new())),
                core_hashes: Rc::new(RefCell::new(Vec::new())),
                nullable: true,
                present: false,
            },
            |mut value| {
                value.nullable = true;
                value.present = true;
                value
            },
        )
    }

    fn assume_non_null(mut self) -> Result<Self, InterpreterError> {
        if !self.present {
            return Err(InterpreterError::new(
                "MIR assumed a null collection was present",
            ));
        }
        self.nullable = false;
        Ok(self)
    }

    fn entries(&self) -> Ref<'_, CollectionEntries> {
        self.entries.borrow()
    }

    fn entries_mut(&self) -> RefMut<'_, CollectionEntries> {
        self.entries.borrow_mut()
    }
}

#[derive(Debug, Clone)]
struct ObjectValue {
    class: crate::class_layout::ClassId,
    properties: Vec<Option<LocalValue>>,
    retained_places: BTreeMap<usize, InterpreterPlace>,
    error_origin: Option<mir::ErrorOriginId>,
}

impl ObjectValue {
    /// A newly allocated object retains no borrowed caller places and has no
    /// checked-error origin; construction and `throw` record those later.
    fn new(class: crate::class_layout::ClassId, properties: Vec<Option<LocalValue>>) -> Self {
        Self {
            class,
            properties,
            retained_places: BTreeMap::new(),
            error_origin: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReturnExpectation {
    Value(mir::Type),
    Discard(mir::Type),
    Void,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CheckedContinuation {
    Register(readiness_set::Registration),
    TransferGroup(transfer_group::Callback),
    PendingFile(file_stream::PendingFileConfiguration),
    Call {
        result: Option<mir::LocalId>,
        error: mir::LocalId,
        success: mir::BlockId,
        failure: mir::BlockId,
    },
    Construct {
        result: mir::LocalId,
        error: mir::LocalId,
        success: mir::BlockId,
        failure: mir::BlockId,
        object: usize,
        class: crate::class_layout::ClassId,
    },
    Indirect {
        result: Option<mir::LocalId>,
        error: mir::LocalId,
        success: mir::BlockId,
        failure: mir::BlockId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CheckedConstruction {
    result: mir::LocalId,
    error: mir::LocalId,
    success: mir::BlockId,
    failure: mir::BlockId,
    call_site: Span,
}

#[derive(Debug, Clone)]
enum EvaluationTask {
    ByteRegion(byte_region::Task),
    ForeignAggregate(foreign_aggregate::Task),
    HostPointer(companion_host::PointerTask),
    Inline(inline_value::Task),
    Rvalue(mir::Rvalue),
    SetPanicSite(Span),
    SetResultPlace(InterpreterPlace),
    Value(mir::ValueExpression),
    Enum(mir::EnumExpression),
    String(mir::StringExpression),
    ParseNullableScalar(mir::ScalarType),
    Mixed(mir::MixedExpression),
    NullableScalar(mir::NullableScalarExpression),
    NullableString(mir::NullableStringExpression),
    NullableMixed(mir::NullableMixedExpression),
    Error(mir::InterfaceExpression),
    NullableError(mir::NullableInterfaceExpression),
    Class(mir::ClassExpression),
    NullableClass(mir::NullableClassExpression),
    SharedReference(mir::SharedReferenceExpression),
    WeakReference(mir::WeakReferenceExpression),
    NullableSharedReference(mir::NullableSharedReferenceExpression),
    NullableWeakReference(mir::NullableWeakReferenceExpression),
    WritableSharedReference(mir::WritableSharedReferenceExpression),
    WritableWeakReference(mir::WritableWeakReferenceExpression),
    NullableWritableSharedReference(mir::NullableWritableSharedReferenceExpression),
    NullableWritableWeakReference(mir::NullableWritableWeakReferenceExpression),
    SharedReferenceAccess(mir::SharedReferenceAccessExpression),
    NullableSharedReferenceAccess(mir::NullableSharedReferenceAccessExpression),
    AssignGroup(Vec<mir::LocalId>),
    BuildSharedReference(mir::SharedPayload),
    BuildNullableSharedSome(mir::SharedPayload),
    BuildNullableWeakSome(mir::SharedPayload),
    FinishSharedShare(mir::SharedPayload, bool),
    FinishWeakCreation(mir::SharedPayload, bool),
    FinishWeakAcquire(mir::SharedPayload, bool),
    FinishNullSafeShare(mir::SharedPayload, bool),
    FinishNullSafeWeakCreation(mir::SharedPayload, bool),
    FinishNullSafeWeakAcquire(mir::SharedPayload, bool),
    FinishSharedPayload(crate::class_layout::ClassId, bool),
    FinishNullableSharedPayload(crate::class_layout::ClassId, bool),
    BuildWritableSharedReference(mir::SharedPayload),
    BuildNullableWritableSharedSome(mir::SharedPayload),
    BuildNullableWritableWeakSome(mir::SharedPayload),
    FinishWritableSharedShare(mir::SharedPayload, bool),
    FinishWritableWeakCreation(mir::SharedPayload, bool),
    FinishWritableWeakAcquire(mir::SharedPayload, bool),
    FinishWritableNullSafeShare(mir::SharedPayload, bool),
    FinishWritableNullSafeWeakCreation(mir::SharedPayload, bool),
    FinishWritableNullSafeWeakAcquire(mir::SharedPayload, bool),
    FinishSharedAccessAcquire {
        payload: mir::SharedPayload,
        writable: bool,
        drop_receiver: bool,
        span: Span,
    },
    FinishNullableSharedAccessAcquire {
        payload: mir::SharedPayload,
        writable: bool,
        drop_receiver: bool,
        span: Span,
    },
    Collection(mir::CollectionExpression),
    NullableCollection(mir::NullableCollectionExpression),
    PayloadEnum(mir::PayloadEnumExpression),
    NullablePayloadEnum(mir::NullablePayloadEnumExpression),
    Function(mir::FunctionExpression),
    NullableFunction(mir::NullableFunctionExpression),
    FinishClosureCreate {
        function_type: mir::FunctionTypeId,
        descriptor: mir::ClosureDescriptorId,
        captures: Vec<mir::ClosureCaptureOperand>,
    },
    BuildNullableFunctionSome(mir::FunctionTypeId),
    AssumeNullableFunctionPresent(mir::FunctionTypeId),
    BuildPayloadEnum {
        ty: mir::PayloadEnumType,
        case: crate::enums::EnumCaseId,
        field_count: usize,
    },
    BuildNullablePayloadEnumSome(mir::PayloadEnumType),
    AfterPayloadEnumCoalesce {
        right: mir::PayloadEnumExpression,
    },
    AfterNullablePayloadEnumCoalesce {
        right: mir::NullablePayloadEnumExpression,
    },
    BuildNullableCollectionSome(mir::CollectionTypeId),
    FinishNullableCollectionCoalesce {
        right: mir::NullableCollectionExpression,
        transfer: bool,
    },
    BuildCollection {
        collection: mir::CollectionTypeId,
        keyed: Vec<bool>,
    },
    BuildCollectionFill {
        collection: mir::CollectionTypeId,
        count_span: Span,
        initialize: bool,
    },
    LoadCollectionValue {
        collection: mir::LocalId,
        index_span: Span,
        transfer: bool,
        positional: bool,
    },
    CollectionAdd {
        collection: mir::LocalId,
        op: mir::CollectionMutationOp,
        has_index: bool,
    },
    CollectionSet(mir::LocalId),
    AssignCollectionIndex(mir::LocalId, bool),
    CollectionClear(mir::LocalId),
    CollectionHas {
        collection: mir::LocalId,
        op: mir::CollectionMembershipOp,
        ownership: mir::MixedOwnership,
    },
    CollectionIndexOf {
        collection: mir::LocalId,
        ownership: mir::MixedOwnership,
    },
    CollectionIsEmpty(mir::LocalId),
    CollectionLength(mir::LocalId),
    CollectionIndexScalar(mir::LocalId, bool),
    CollectionKeyScalar(mir::LocalId),
    CollectionKeyString(mir::LocalId),
    DictionaryGet {
        collection: mir::LocalId,
        expected: mir::Type,
        access: mir::NullableCollectionAccess,
    },
    CollectionIndexClass {
        collection: mir::LocalId,
        class: crate::class_layout::ClassId,
        transfer: bool,
        positional: bool,
    },
    CollectionIndexShared {
        collection: mir::LocalId,
        class: mir::SharedPayload,
        weak: bool,
        nullable: bool,
        transfer: bool,
        positional: bool,
    },
    CollectionIndexWritableShared {
        collection: mir::LocalId,
        payload: mir::SharedPayload,
        weak: bool,
        nullable: bool,
        transfer: bool,
        positional: bool,
    },
    CollectionIndexSharedAccess {
        collection: mir::LocalId,
        payload: mir::SharedPayload,
        writable: bool,
        nullable: bool,
        remove: bool,
        positional: bool,
    },
    BuildClassNew {
        class: crate::class_layout::ClassId,
        properties: Vec<mir::PropertyValue>,
        constructor: Option<mir::FunctionId>,
        argument_count: usize,
        argument_places: Vec<Option<InterpreterPlace>>,
        property_expression_count: usize,
        temporary_arg_drops: Vec<usize>,
        checked: Option<CheckedConstruction>,
        call_site: Span,
    },
    FinishClassNew {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    BuildNullableSome,
    BuildNullableScalarSome(mir::ScalarType),
    BuildNullableClassSome(crate::class_layout::ClassId),
    BuildInterface(mir::InterfaceVtableId),
    BuildValueInterface(mir::InterfaceVtableId),
    ErrorMessage,
    BuildNullableErrorSome(mir::InterfaceTypeId),
    ConvertInterfaceView {
        interface: mir::InterfaceTypeId,
        nullable: bool,
    },
    BuildMixedValue(mir::MixedTag),
    BuildMixedString,
    BuildMixedClass(bool),
    BuildMixedPayloadEnum,
    BuildMixedInterface {
        interface: mir::InterfaceTypeId,
        payload_owned: bool,
    },
    BuildMixedFunction(bool),
    BuildNullableMixedPayloadEnum,
    OwnMixed,
    BuildNullableMixedSome,
    WrapNullable(mir::Type),
    AfterNullableMixedCoalesce {
        right: mir::NullableMixedExpression,
        left_ownership: mir::MixedOwnership,
    },
    OwnNullableMixed(mir::MixedOwnership),
    NullableScalarIsPresent,
    NullableClassIsPresent(Option<crate::class_layout::ClassId>),
    ClassIs {
        target: crate::class_layout::ClassId,
        owned: Option<crate::class_layout::ClassId>,
    },
    NullableCollectionIsPresent(Option<mir::CollectionTypeId>),
    NullableSharedReferenceIsPresent(bool),
    NullableWeakReferenceIsPresent(bool),
    NullableWritableSharedReferenceIsPresent(bool),
    NullableWritableWeakReferenceIsPresent(bool),
    NullableSharedReferenceAccessIsPresent {
        owned: bool,
        writable: bool,
    },
    NullableMixedIsPresent(mir::MixedOwnership),
    NullableErrorIsPresent,
    NullableFunctionIsPresent,
    MixedIs {
        tag: mir::MixedTag,
        ownership: mir::MixedOwnership,
    },
    AfterIntegerCoalesce(mir::IntegerExpression),
    AfterFloatCoalesce(mir::FloatExpression),
    AfterBoolCoalesce(mir::BoolExpression),
    AfterEnumCoalesce(mir::EnumExpression),
    AfterStringCoalesce(mir::StringExpression),
    EnumBackingInt(crate::enums::EnumId),
    EnumBackingString(crate::enums::EnumId),
    NullableEnumBackingInt(crate::enums::EnumId),
    NullableEnumBackingString(crate::enums::EnumId),
    AfterNullableScalarCoalesce(mir::NullableScalarExpression),
    AfterNullableStringCoalesce(mir::NullableStringExpression),
    AfterClassCoalesce {
        right: mir::ClassExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishClassCoalesceRight(Option<crate::class_layout::ClassId>),
    AfterNullableClassCoalesce {
        right: mir::NullableClassExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishNullableClassCoalesceRight(Option<crate::class_layout::ClassId>),
    AfterSharedCoalesce {
        right: mir::SharedReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishSharedCoalesceRight(bool),
    AfterNullableSharedCoalesce {
        right: mir::NullableSharedReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishNullableSharedCoalesceRight(bool),
    AfterWeakCoalesce {
        right: mir::WeakReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishWeakCoalesceRight(bool),
    AfterNullableWeakCoalesce {
        right: mir::NullableWeakReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishNullableWeakCoalesceRight(bool),
    AfterWritableSharedCoalesce {
        right: mir::WritableSharedReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishWritableSharedCoalesceRight(bool),
    AfterNullableWritableSharedCoalesce {
        right: mir::NullableWritableSharedReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishNullableWritableSharedCoalesceRight(bool),
    AfterWritableWeakCoalesce {
        right: mir::WritableWeakReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishWritableWeakCoalesceRight(bool),
    AfterNullableWritableWeakCoalesce {
        right: mir::NullableWritableWeakReferenceExpression,
        left_owned: bool,
        transfer: bool,
    },
    FinishNullableWritableWeakCoalesceRight(bool),
    AfterNullSafeProperty {
        property: crate::class_layout::PropertyId,
        result: mir::Type,
        owned_receiver: Option<crate::class_layout::ClassId>,
    },
    AfterNullSafeCall {
        function: mir::FunctionId,
        args: Vec<mir::Rvalue>,
        result: mir::Type,
        owned_receiver: Option<crate::class_layout::ClassId>,
        call_site: Span,
    },
    AfterNullSafeStatementCall {
        function: mir::FunctionId,
        args: Vec<mir::Rvalue>,
        owned_receiver: Option<crate::class_layout::ClassId>,
        call_site: Span,
    },
    NullableStringCompare(mir::CompareOp),
    Format(mir::FormatExpression),
    BuildFormat(mir::FormatExpression),
    ReadLine(Span),
    ReadFileBytes(mir::CollectionTypeId, Span),
    /// `CString::from` (`span`, panicking on NUL) or `tryFrom` (`None`,
    /// absent on NUL) over the string on the value stack.
    ForeignString {
        collection: mir::CollectionTypeId,
        span: Option<Span>,
    },
    AllocateBytes(mir::CollectionTypeId, Span),
    WriteStderr,
    StringConcat(usize),
    StringIntrinsic {
        kind: mir::StringIntrinsicKind,
        result: mir::Type,
        argument_count: usize,
        span: Span,
        argument_spans: Vec<Span>,
    },
    StringDisplay,
    StringCompare(mir::CompareOp),
    Echo,
    PanicString(Span),
    Integer(mir::IntegerExpression),
    IntegerUnary {
        op: mir::IntegerUnaryOp,
        span: Span,
    },
    IntegerBinary {
        op: mir::IntegerBinaryOp,
        span: Span,
        right_span: Span,
    },
    IntegerConvert {
        target: IntegerType,
        operation_span: Span,
        primary_span: Span,
        /// P1109, or P1701 for a conversion to a C boundary type.
        code: &'static str,
    },
    /// `CLong::tryFrom`: the converted value, or the absent value.
    IntegerTryConvert(IntegerType),
    FloatToInt {
        operation_span: Span,
        primary_span: Span,
    },
    Float(mir::FloatExpression),
    FloatNegate,
    FloatBinary(mir::FloatBinaryOp),
    IntToFloat,
    Bool(mir::BoolExpression),
    Compare(mir::CompareOp),
    PayloadEnumCompare(mir::CompareOp),
    NullablePayloadEnumCompare(mir::CompareOp),
    NullablePayloadEnumIsPresent,
    Not,
    AfterAnd(mir::BoolExpression),
    AfterOr(mir::BoolExpression),
    Xor,
    Invoke {
        function: mir::FunctionId,
        argument_count: usize,
        argument_places: Vec<Option<InterpreterPlace>>,
        expectation: ReturnExpectation,
        temporary_arg_drops: Vec<usize>,
        call_site: Span,
    },
    InvokeChecked {
        function: mir::FunctionId,
        argument_count: usize,
        argument_places: Vec<Option<InterpreterPlace>>,
        continuation: CheckedContinuation,
        temporary_arg_drops: Vec<usize>,
        call_site: Span,
    },
    InvokeIndirect {
        interface_entry: Option<mir::FunctionId>,
        function_type: mir::FunctionTypeId,
        invocation_mode: mir::FunctionInvocationMode,
        argument_count: usize,
        argument_places: Vec<Option<InterpreterPlace>>,
        result: Option<mir::LocalId>,
        continuation: mir::BlockId,
        call_site: Span,
    },
    InvokeCheckedIndirect {
        interface_entry: Option<mir::FunctionId>,
        function_type: mir::FunctionTypeId,
        invocation_mode: mir::FunctionInvocationMode,
        argument_count: usize,
        argument_places: Vec<Option<InterpreterPlace>>,
        continuation: CheckedContinuation,
        call_site: Span,
    },
    FinishCheckedIo {
        operation: mir::CheckedIoOperation,
        result: Option<mir::LocalId>,
        error: mir::LocalId,
        success: mir::BlockId,
        failure: mir::BlockId,
        span: Span,
    },
    FinishStatement,
    DropTemporaryValues(Vec<OwnedDrop>),
    Assign(mir::LocalId),
    AssignOrigin {
        target: mir::LocalId,
        origin: Option<InterpreterPlace>,
    },
    AssignStatic(mir::StaticId),
    AssignProperty {
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
        kind: mir::PropertyWriteKind,
    },
    DropClass(mir::LocalId),
    DropShared(mir::LocalId),
    DropWeak(mir::LocalId),
    DropWritableShared(mir::LocalId),
    DropWritableWeak(mir::LocalId),
    DropSharedAccess(mir::LocalId),
    ReleaseShared(SharedControl),
    ReleaseWeak(SharedControl),
    ReleaseWritableShared(WritableSharedControl),
    ReleaseWritableWeak(WritableSharedControl),
    ReleaseSharedAccess {
        control: WritableSharedControl,
        writable: bool,
    },
    DropCollection(mir::LocalId),
    DropPayloadEnum(mir::LocalId),
    DropInlineValue(mir::LocalId),
    ReleaseInlineValue(crate::inline_value::InlineValue),
    RetainInlineClaims,
    DropFunction(mir::LocalId),
    DropFunctionValue(FunctionValue),
    DropObject {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    ReleaseCollectionView(usize),
    DropObjectPhase {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    DropObjectProperties {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    FreeObject {
        object: usize,
        class: crate::class_layout::ClassId,
    },
    CleanupFrame,
    ReturnValue {
        ty: mir::Type,
        place: Option<InterpreterPlace>,
    },
    ReturnVoid,
    Branch {
        then_block: mir::BlockId,
        else_block: mir::BlockId,
    },
}

struct CallFrame {
    id: u64,
    function: mir::FunctionId,
    block: mir::BlockId,
    statement_index: usize,
    entered_block: bool,
    locals: Vec<Option<LocalValue>>,
    local_origins: Vec<Option<InterpreterPlace>>,
    tasks: Vec<EvaluationTask>,
    values: EvaluationStack,
    returned_place: Option<InterpreterPlace>,
    statement_temporary_drops: Vec<OwnedDrop>,
    caller_expectation: Option<ReturnExpectation>,
    checked_continuation: Option<CheckedContinuation>,
    indirect_continuation: Option<(Option<mir::LocalId>, mir::BlockId)>,
    entered_from: Option<Span>,
    active_panic_site: Span,
    closure_environment: Option<ClosureEnvironmentHandle>,
    consume_closure_environment: bool,
    /// For a C-callable function C called (Decision 0148 section 13): the
    /// site of the outbound foreign call in progress, which the Call Path
    /// shows below a `[foreign call]` frame, or `None` when C called it
    /// outside any foreign call and its chain starts anew.
    foreign_caller: Option<Option<Span>>,
}

/// Evaluated borrowed call results carry their actual place alongside the
/// value. Ordinary operations discard that identity; view conversions preserve
/// it explicitly. A lifetime root is never used as a replacement address.
#[derive(Default)]
struct EvaluationStack {
    values: Vec<EvaluationValue>,
    places: Vec<Option<InterpreterPlace>>,
}

impl EvaluationStack {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn push(&mut self, value: EvaluationValue) {
        self.values.push(value);
        self.places.push(None);
    }

    fn pop(&mut self) -> Option<EvaluationValue> {
        self.places.pop();
        self.values.pop()
    }

    fn drain(&mut self, range: std::ops::RangeFrom<usize>) -> std::vec::Drain<'_, EvaluationValue> {
        self.places.truncate(range.start);
        self.values.drain(range)
    }

    fn place(&self) -> Option<InterpreterPlace> {
        self.places.last().copied().flatten()
    }

    fn set_place(&mut self, place: Option<InterpreterPlace>) {
        *self.places.last_mut().expect("evaluated result value") = place;
    }
}

struct Interpreter<'program> {
    program: &'program mir::Program,
    monotonic_clock: fn() -> Result<u64, doria_time::ClockFailure>,
    /// Where the program's standard streams are: captured, or the host
    /// process's own (`host`).
    streams: host::Streams,
    stdout: host::OutputSink,
    stderr: host::OutputSink,
    /// Standard input: everything supplied, or, in a host process, what
    /// the program has read of the host's input so far.
    stdin: Vec<u8>,
    stdin_cursor: usize,
    stdin_buffered_end: usize,
    stdin_eof_observed: bool,
    /// Whether a host process has read to the end of its standard input.
    stdin_host_eof: bool,
    io_faults: MirIoFaults,
    io_trace: MirIoTrace,
    files: BTreeMap<String, Vec<u8>>,
    file_owners: BTreeMap<usize, file_stream::FileOwner>,
    programs: BTreeMap<String, MirProgram>,
    child_processes: BTreeMap<usize, child_process::ChildEmulation>,
    next_process_id: i64,
    readiness_sets: BTreeMap<usize, readiness_set::SetOwner>,
    transfer_plans: BTreeMap<usize, transfer_plan::PlanOwner>,
    transfer_groups: BTreeMap<usize, transfer_group::GroupOwner>,
    cancellation_states: BTreeMap<u128, inline_value::CancellationState>,
    terminal: terminal::State,
    pending_requests: BTreeMap<usize, file_stream::RequestView>,
    /// What holds each standard device against other access, as the
    /// runtime's device loans do.
    standard_claims: [Option<StandardClaim>; 3],
    standard_source_homes: [usize; 3],
    heap: BTreeMap<usize, ObjectValue>,
    interface_collections: BTreeMap<usize, CollectionValue>,
    collection_iterators: BTreeMap<usize, (CollectionValue, usize)>,
    borrowed_collections: BTreeMap<usize, BorrowedCollection>,
    /// `string->byteRegion` storage: each viewed string's bytes as a `Bytes`
    /// collection, kept alive exactly as long as the string (held weakly).
    string_regions: BTreeMap<usize, (std::rc::Weak<str>, Rc<RefCell<CollectionEntries>>)>,
    payload_projections: Vec<PayloadProjection>,
    next_borrowed_collection: u64,
    statics: Vec<LocalValue>,
    next_object: usize,
    next_frame: u64,
    next_closure_environment: usize,
    closure_environments: BTreeMap<ClosureEnvironmentHandle, ClosureEnvironmentValue>,
    active_closure_fields: BTreeMap<(ClosureEnvironmentHandle, usize), InterpreterPlace>,
    closure_environment_allocations: usize,
    frames: Vec<CallFrame>,
    limits: InterpreterLimits,
    executed_blocks: usize,
    pending_panic: Option<&'static str>,
    /// The native companion library that runs the program's unsafe regions
    /// (Decision 0148 sections 22 and 23), and the region calls in progress.
    companion: Option<companion_host::LoadedCompanion>,
    region_calls: Vec<companion_host::ActiveRegionCall>,
    /// The host handle table (Decision 0148 section 23): handle `n` holds
    /// entry `n - 1`.
    handles: Vec<Option<LocalValue>>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirIoWriteFailure {
    BrokenPipe,
    Other,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MirIoFailureReason {
    NotFound,
    PermissionDenied,
    InvalidInput,
    Interrupted,
    ResourceExhausted,
    Unsupported,
    Closed,
    #[default]
    Other,
}

impl MirIoFailureReason {
    fn compiler_reason(self) -> crate::compiler_known_io::IoErrorReason {
        use crate::compiler_known_io::IoErrorReason;

        match self {
            Self::NotFound => IoErrorReason::NotFound,
            Self::PermissionDenied => IoErrorReason::PermissionDenied,
            Self::InvalidInput => IoErrorReason::InvalidInput,
            Self::Interrupted => IoErrorReason::Interrupted,
            Self::ResourceExhausted => IoErrorReason::ResourceExhausted,
            Self::Unsupported => IoErrorReason::Unsupported,
            Self::Closed => IoErrorReason::Closed,
            Self::Other => IoErrorReason::Other,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct MirIoFaults {
    pub prompt_write: Option<MirIoWriteFailure>,
    pub stdout_flush: Option<MirIoWriteFailure>,
    pub stdout_write: Option<MirIoWriteFailure>,
    pub stderr_write: Option<MirIoWriteFailure>,
    pub stdin_line_read: bool,
    pub stdin_bytes_read: bool,
    pub file_read: bool,
    pub file_write: bool,
    pub file_close: bool,
    pub line_allocation: bool,
    pub failure_reason: MirIoFailureReason,
    pub system_code: Option<i64>,
    /// Explicit progress supplied by a transfer fault. `None` means unknown,
    /// not zero; known progress also commits the corresponding input/output
    /// prefix before the checked failure is delivered.
    pub transferred_byte_count: Option<usize>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct MirIoTrace {
    pub prompt_writes: usize,
    pub stdout_flushes: usize,
    pub stdin_line_reads: usize,
    pub file_opens: usize,
    pub file_reads: usize,
    pub file_writes: usize,
    pub file_close_attempts: usize,
    /// Every launch request, in order, whether or not the program exists.
    pub spawns: Vec<MirSpawn>,
    /// Children whose cleanup policy ran at destruction, by policy case name.
    #[serde(deserialize_with = "child_process::deserialize_cleanup_policies")]
    pub cleanups: Vec<&'static str>,
}

/// One `Command::spawn` request seen by the interpreter.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct MirSpawn {
    pub program: String,
    pub shell: bool,
    pub arguments: Vec<String>,
    pub environment: Vec<(String, String)>,
    pub removed_environment: Vec<String>,
    pub directory: Option<String>,
}

/// A scripted child for the interpreter's sandbox. A spawn finds its program
/// by the executable path, or by the script text for `Command::shell`.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct MirProgram {
    pub output: Vec<u8>,
    pub errors: Vec<u8>,
    /// Bytes written to the child's input are appended to its output, and the
    /// child exits only once its input is closed (like `cat`).
    pub echo_input: bool,
    /// `None` runs until terminated.
    pub exit: Option<MirExitStatus>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirExitStatus {
    Exited(i64),
    Signaled(i64),
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct MirIo {
    pub stdin: Vec<u8>,
    pub files: BTreeMap<String, Vec<u8>>,
    /// Program arguments handed to a `main(List<string> $args)` (decision
    /// 0099). These are the arguments only — the executable path is stripped by
    /// the entry glue, so element 0 is the first real argument.
    pub args: Vec<String>,
    /// Programs a spawned child can run; anything else is not found.
    pub programs: BTreeMap<String, MirProgram>,
    /// Deterministic host failures used to verify the shared standard-I/O
    /// contract without depending on platform-specific devices.
    pub faults: MirIoFaults,
    /// The terminal behind standard input and output. `None` runs the
    /// program as if both were redirected.
    pub terminal: Option<MirTerminal>,
    /// The resolved link inputs the native companion library of a program
    /// with unsafe regions builds with (Decision 0148 section 23).
    pub linking: crate::native_link::NativeLinking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpreterIoOutput {
    pub output: InterpreterOutput,
    pub files: BTreeMap<String, Vec<u8>>,
    pub trace: MirIoTrace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InterpreterMetrics {
    closure_environment_allocations: usize,
    live_closure_environments: usize,
    borrowed_collection_sources: usize,
    payload_projection_paths: usize,
}

enum StepOutcome {
    Continue,
    CleanExit,
    EntryReturned(FunctionOutcome),
    RuntimePanic(RuntimePanicEvent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimePanicEvent {
    code: &'static str,
    operation_span: Span,
    primary_span: Span,
    facts: Vec<RuntimeFact>,
    explanation: Option<String>,
}

enum CollectionAccessError {
    Catalogued(&'static str),
    Bounds {
        code: &'static str,
        index: i64,
        length: usize,
    },
}

pub fn interpret(program: &mir::Program) -> Result<InterpreterOutput, InterpreterError> {
    Ok(interpret_with_io(program, MirIo::default())?.output)
}

pub fn interpret_with_io(
    program: &mir::Program,
    io: MirIo,
) -> Result<InterpreterIoOutput, InterpreterError> {
    interpret_internal(program, InterpreterLimits::default(), io)
}

pub fn interpret_with_limits(
    program: &mir::Program,
    limits: InterpreterLimits,
) -> Result<InterpreterOutput, InterpreterError> {
    Ok(interpret_internal(program, limits, MirIo::default())?.output)
}

fn interpret_internal(
    program: &mir::Program,
    limits: InterpreterLimits,
    io: MirIo,
) -> Result<InterpreterIoOutput, InterpreterError> {
    // A program with unsafe code runs in a host process of its own, whose
    // standard streams C code shares with the program.
    if host::needs_host(program) {
        return host::run_in_host(program, limits, io);
    }
    Ok(interpret_internal_observed(program, limits, io)?.0)
}

fn interpret_internal_observed(
    program: &mir::Program,
    limits: InterpreterLimits,
    io: MirIo,
) -> Result<(InterpreterIoOutput, InterpreterMetrics), InterpreterError> {
    interpret_internal_with_clock(program, limits, io, doria_time::monotonic_nanoseconds)
}

fn interpret_internal_with_clock(
    program: &mir::Program,
    limits: InterpreterLimits,
    io: MirIo,
    monotonic_clock: fn() -> Result<u64, doria_time::ClockFailure>,
) -> Result<(InterpreterIoOutput, InterpreterMetrics), InterpreterError> {
    let execution = execute(
        program,
        limits,
        io,
        monotonic_clock,
        host::Streams::Captured,
    )?;
    Ok((execution.output, execution.metrics))
}

/// One interpretation, run in this process.
struct Execution {
    output: InterpreterIoOutput,
    metrics: InterpreterMetrics,
    ending: host::Ending,
}

fn execute(
    program: &mir::Program,
    limits: InterpreterLimits,
    io: MirIo,
    monotonic_clock: fn() -> Result<u64, doria_time::ClockFailure>,
    streams: host::Streams,
) -> Result<Execution, InterpreterError> {
    crate::mir_validation::validate_program(program)
        .map_err(|error| InterpreterError::new(error.message))?;
    let entry = function_in(program, program.entry)?;
    // Decision 0099: the entry takes either no parameters or one `List<string>`
    // of program arguments, which the glue owns and lends to `main`.
    let entry_argument_collection = match entry.params.as_slice() {
        [] => None,
        [parameter] => match entry.locals[parameter.0].ty {
            mir::Type::Collection(collection) => Some(collection),
            _ => {
                return Err(InterpreterError::new(
                    "MIR entry parameter must be the `List<string>` argument list",
                ));
            }
        },
        _ => {
            return Err(InterpreterError::new(
                "MIR entry function declares more than one parameter",
            ));
        }
    };
    let entry_arguments = entry_argument_collection.map(|collection| {
        LocalValue::Collection(CollectionValue::new(
            collection,
            io.args
                .iter()
                .map(|argument| {
                    (
                        None,
                        LocalValue::String(SharedString::from(argument.as_str())),
                    )
                })
                .collect(),
        ))
    });

    let mut interpreter = Interpreter::new(program, limits, io, monotonic_clock, streams)?;
    let entry_frame_arguments: Vec<LocalValue> = entry_arguments.into_iter().collect();
    interpreter.push_frame(
        program.entry,
        &entry_frame_arguments,
        &vec![None; entry_frame_arguments.len()],
        None,
        None,
    )?;

    loop {
        match interpreter.step()? {
            StepOutcome::Continue => {}
            StepOutcome::CleanExit => {
                interpreter.terminal_ending();
                let output = InterpreterOutput {
                    stdout: interpreter.stdout.captured(),
                    stderr: interpreter.stderr.captured(),
                    exit_status: 0,
                    runtime_diagnostic: None,
                };
                return Ok(interpreter.execution(output, host::Ending::Runtime));
            }
            StepOutcome::RuntimePanic(event) => {
                interpreter.terminal_ending();
                let output = interpreter.runtime_panic_output(event);
                return Ok(interpreter.execution(output, host::Ending::Runtime));
            }
            StepOutcome::EntryReturned(outcome) => {
                interpreter.terminal_ending();
                let output = interpreter.finish_entry(entry, outcome)?;
                // The runtime reports a panic or an error that left the
                // entry and ends the process itself; a returned status
                // ends it as C's `main` returning does.
                let ending = if output.runtime_diagnostic.is_some() {
                    host::Ending::Runtime
                } else {
                    host::Ending::Returned
                };
                return Ok(interpreter.execution(output, ending));
            }
        }
    }
}

fn static_local_value(
    program: &mir::Program,
    value: &mir::StaticValue,
    ty: mir::Type,
) -> Result<LocalValue, InterpreterError> {
    match (value, ty) {
        (mir::StaticValue::Scalar(value), mir::Type::NullableScalar(expected))
            if value.ty() == expected =>
        {
            Ok(LocalValue::NullableScalar {
                ty: expected,
                value: Some(*value),
            })
        }
        (mir::StaticValue::Scalar(value), mir::Type::Scalar(expected))
            if value.ty() == expected =>
        {
            Ok(LocalValue::Scalar(*value))
        }
        (mir::StaticValue::String(value), mir::Type::String) => {
            Ok(LocalValue::String(SharedString::from(value.as_str())))
        }
        (mir::StaticValue::String(value), mir::Type::NullableString) => Ok(
            LocalValue::NullableString(Some(SharedString::from(value.as_str()))),
        ),
        (mir::StaticValue::Null, mir::Type::NullableScalar(expected)) => {
            Ok(LocalValue::NullableScalar {
                ty: expected,
                value: None,
            })
        }
        (mir::StaticValue::Null, mir::Type::NullableString) => Ok(LocalValue::NullableString(None)),
        (mir::StaticValue::Null, mir::Type::NullableFunction(function_type)) => {
            Ok(LocalValue::NullableFunction {
                function_type,
                value: None,
            })
        }
        (mir::StaticValue::Null, mir::Type::NullableForeignAggregate(aggregate)) => {
            Ok(LocalValue::NullableForeignAggregate {
                ty: aggregate,
                value: None,
            })
        }
        (mir::StaticValue::ForeignAggregate(value), mir::Type::ForeignAggregate(expected))
            if value.ty == expected =>
        {
            Ok(LocalValue::ForeignAggregate(
                c_value::ForeignAggregateValue::from_constant(value),
            ))
        }
        (
            mir::StaticValue::ForeignAggregate(value),
            mir::Type::NullableForeignAggregate(expected),
        ) if value.ty == expected => Ok(LocalValue::NullableForeignAggregate {
            ty: expected,
            value: Some(c_value::ForeignAggregateValue::from_constant(value)),
        }),
        (mir::StaticValue::Null, mir::Type::NullablePayloadEnum(payload)) => {
            Ok(LocalValue::NullablePayloadEnum {
                ty: payload,
                value: None,
            })
        }
        (
            mir::StaticValue::PayloadEnum(value),
            mir::Type::PayloadEnum(expected) | mir::Type::NullablePayloadEnum(expected),
        ) if value.ty == expected => {
            let definition = program
                .enums
                .get(expected.id.0)
                .filter(|definition| definition.id == expected.id)
                .ok_or_else(|| InterpreterError::new("payload enum static type does not exist"))?;
            let case = definition
                .cases
                .get(value.case.index)
                .filter(|case| case.id == value.case)
                .ok_or_else(|| InterpreterError::new("payload enum static case does not exist"))?;
            let fields = value
                .fields
                .iter()
                .zip(&case.payload)
                .map(|(field, definition)| static_local_value(program, field, definition.ty))
                .collect::<Result<Vec<_>, _>>()?;
            let value = PayloadEnumValue {
                ty: expected,
                case: value.case,
                moved_fields: vec![false; fields.len()],
                fields,
            };
            Ok(if matches!(ty, mir::Type::NullablePayloadEnum(_)) {
                LocalValue::NullablePayloadEnum {
                    ty: expected,
                    value: Some(value),
                }
            } else {
                LocalValue::PayloadEnum(value)
            })
        }
        _ => Err(InterpreterError::new(
            "MIR static initializer does not match its declared type",
        )),
    }
}

impl<'a> Interpreter<'a> {
    fn new(
        program: &'a mir::Program,
        limits: InterpreterLimits,
        io: MirIo,
        monotonic_clock: fn() -> Result<u64, doria_time::ClockFailure>,
        streams: host::Streams,
    ) -> Result<Self, InterpreterError> {
        let statics = program
            .statics
            .iter()
            .map(|property| static_local_value(program, &property.initializer, property.ty))
            .collect::<Result<Vec<_>, _>>()?;
        // The companion's C code writes to the standard streams of the
        // process it runs in, so it runs only in a host process of the
        // program's own. One host process runs one interpretation, which
        // keeps the shared runtime's single attached host and Doria thread.
        let companion = if program.companion.is_empty() {
            None
        } else if streams == host::Streams::Host {
            Some(companion_host::LoadedCompanion::load(program, &io.linking)?)
        } else {
            return Err(InterpreterError::new(
                "a program with unsafe code runs under the interpreter in a host process of its own",
            ));
        };
        Ok(Self {
            program,
            monotonic_clock,
            streams,
            stdout: host::OutputSink::new(streams, host::HostStream::Output),
            stderr: host::OutputSink::new(streams, host::HostStream::Error),
            stdin: match streams {
                host::Streams::Captured => io.stdin,
                // The host's own input, read as the program reads it.
                host::Streams::Host => Vec::new(),
            },
            stdin_cursor: 0,
            stdin_buffered_end: 0,
            stdin_eof_observed: false,
            stdin_host_eof: false,
            io_faults: io.faults,
            io_trace: MirIoTrace::default(),
            files: io.files,
            file_owners: BTreeMap::new(),
            programs: io.programs,
            child_processes: BTreeMap::new(),
            next_process_id: 1000,
            readiness_sets: BTreeMap::new(),
            transfer_plans: BTreeMap::new(),
            transfer_groups: BTreeMap::new(),
            cancellation_states: BTreeMap::new(),
            terminal: terminal::State::new(io.terminal),
            pending_requests: BTreeMap::new(),
            standard_claims: [None; 3],
            // Canonical process-owned opaque homes, matching the native static
            // source homes. Reserve identities only: no object or buffer alloc.
            standard_source_homes: [1, 2, 3],
            heap: BTreeMap::new(),
            interface_collections: BTreeMap::new(),
            collection_iterators: BTreeMap::new(),
            borrowed_collections: BTreeMap::new(),
            string_regions: BTreeMap::new(),
            payload_projections: Vec::new(),
            next_borrowed_collection: 0,
            statics,
            next_object: 4,
            next_frame: 1,
            next_closure_environment: 0,
            closure_environments: BTreeMap::new(),
            active_closure_fields: BTreeMap::new(),
            closure_environment_allocations: 0,
            frames: Vec::new(),
            limits,
            executed_blocks: 0,
            pending_panic: None,
            companion,
            region_calls: Vec::new(),
            handles: Vec::new(),
        })
    }

    /// What one finished interpretation leaves: its output, files, trace
    /// and metrics, and how a host process ends with it.
    fn execution(self, output: InterpreterOutput, ending: host::Ending) -> Execution {
        Execution {
            metrics: InterpreterMetrics {
                closure_environment_allocations: self.closure_environment_allocations,
                live_closure_environments: self.closure_environments.len(),
                borrowed_collection_sources: self.borrowed_collections.len(),
                payload_projection_paths: self.payload_projections.len(),
            },
            output: InterpreterIoOutput {
                output,
                files: self.files,
                trace: self.io_trace,
            },
            ending,
        }
    }

    fn step(&mut self) -> Result<StepOutcome, InterpreterError> {
        // Nested value transport reports typed panics at the execution boundary;
        // malformed MIR remains an interpreter error instead of a language panic.
        let outcome = match self.step_inner() {
            Err(InterpreterError {
                runtime_panic: Some(code),
                ..
            }) => self.runtime_panic_step(code),
            result => result,
        }?;
        // A write to a host stream that failed ends the program as the
        // runtime ends a native one: a closed reader ends it cleanly, and
        // any other failure panics on standard output (P1407) or aborts on
        // standard error with status 101.
        if let Some(failure) = self.stdout.take_failure() {
            return match failure {
                MirIoWriteFailure::BrokenPipe => Ok(StepOutcome::CleanExit),
                MirIoWriteFailure::Other => self.runtime_panic_step("P1407"),
            };
        }
        if let Some(failure) = self.stderr.take_failure() {
            if failure == MirIoWriteFailure::BrokenPipe {
                return Ok(StepOutcome::CleanExit);
            }
            self.end_host_process(
                InterpreterOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    exit_status: 101,
                    runtime_diagnostic: None,
                },
                host::Ending::Runtime,
            );
        }
        Ok(outcome)
    }

    fn step_inner(&mut self) -> Result<StepOutcome, InterpreterError> {
        if let Some(code) = self.pending_panic.take() {
            return self.runtime_panic_step(code);
        }
        let task = self.frames.last_mut().and_then(|frame| frame.tasks.pop());
        if let Some(task) = task {
            return self.execute_task(task);
        }
        // Each unsafe region runs as one call into the native companion.
        if let Some((function, region)) = self.region_at_current_block()? {
            return self.run_region(function, region);
        }
        // A host operation's call of an extern declaration's function runs
        // through its binding entry.
        if let Some(function) = self.binding_at_current_frame()? {
            return self.run_binding(function);
        }

        self.enter_current_block()?;
        let (function_id, block_id, statement_index) = {
            let frame = self.current_frame()?;
            (frame.function, frame.block, frame.statement_index)
        };
        let function = function_in(self.program, function_id)?;
        let block = block_in(function, block_id)?;

        if let Some(statement) = block.statements.get(statement_index).cloned() {
            self.current_frame_mut()?.statement_index += 1;
            self.current_frame_mut()?
                .tasks
                .push(EvaluationTask::FinishStatement);
            return self.execute_statement(function, statement);
        }

        self.execute_terminator(function, block.terminator.clone())
    }

    fn enter_current_block(&mut self) -> Result<(), InterpreterError> {
        if self.current_frame()?.entered_block {
            return Ok(());
        }
        if let Some(limit) = self.limits.max_executed_blocks {
            if self.executed_blocks >= limit {
                return Err(InterpreterError::new(format!(
                    "MIR interpreter reached the explicit test execution limit of {limit} basic blocks"
                )));
            }
        }
        self.executed_blocks += 1;
        self.current_frame_mut()?.entered_block = true;
        Ok(())
    }

    fn execute_statement(
        &mut self,
        function: &mir::Function,
        statement: mir::Statement,
    ) -> Result<StepOutcome, InterpreterError> {
        match statement {
            mir::Statement::SetDiagnosticSite { span } => self.set_active_panic_site(span)?,
            mir::Statement::CompletePendingRequest {
                request, outcome, ..
            } => {
                self.complete_pending_request(request, outcome)?;
            }
            // A borrowed descriptor's lexical lifetime ends without
            // dropping its storage: a writable binding that borrows the
            // descriptor keeps reading it.
            mir::Statement::EndBorrow { .. } => {}
            mir::Statement::AssignRegionIndex {
                region,
                index,
                value,
                index_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::Set {
                        region,
                        span: index_span,
                    }));
                frame.tasks.push(EvaluationTask::Rvalue(value));
                frame.tasks.push(EvaluationTask::Rvalue(index));
            }
            mir::Statement::CopyWithinByteRegion {
                region,
                offset,
                length,
                destination,
                span,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::CopyWithin {
                        region,
                        span,
                    }));
                frame.tasks.push(EvaluationTask::Rvalue(destination));
                frame.tasks.push(EvaluationTask::Rvalue(length));
                frame.tasks.push(EvaluationTask::Rvalue(offset));
            }
            mir::Statement::AdvanceCollectionIterator { receiver, .. } => {
                let carrier = self.error_local(receiver)?;
                let (source, position) = self
                    .collection_iterators
                    .get_mut(&carrier.object)
                    .ok_or_else(|| InterpreterError::new("cursor was used after destruction"))?;
                if *position < source.entries().len() {
                    *position += 1;
                }
            }
            mir::Statement::BindClosureEnvironment {
                environment,
                bindings,
            } => {
                self.bind_closure_environment(function, environment, &bindings)?;
            }
            mir::Statement::BindPayloadEnumFields {
                source,
                ty,
                case,
                nullable,
                mode,
                targets,
            } => {
                let definition = self
                    .program
                    .enums
                    .get(ty.id.0)
                    .filter(|definition| definition.id == ty.id)
                    .ok_or_else(|| InterpreterError::new("payload enum type does not exist"))?;
                let case_definition = definition
                    .cases
                    .get(case.index)
                    .filter(|definition| definition.id == case)
                    .ok_or_else(|| InterpreterError::new("payload enum case does not exist"))?;
                let field_types = case_definition
                    .payload
                    .iter()
                    .map(|field| field.ty)
                    .collect::<Vec<_>>();
                let source_value = self
                    .current_frame_mut()?
                    .locals
                    .get_mut(source.0)
                    .and_then(Option::as_mut)
                    .ok_or_else(|| InterpreterError::new("payload binding source is empty"))?;
                let payload = match source_value {
                    LocalValue::PayloadEnum(value) if !nullable && value.ty == ty => value,
                    LocalValue::NullablePayloadEnum {
                        ty: actual,
                        value: Some(value),
                    } if nullable && *actual == ty => value,
                    LocalValue::NullablePayloadEnum { value: None, .. } => {
                        return Err(InterpreterError::new(
                            "MIR payload binding projected an absent nullable enum",
                        ));
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR payload binding source has an incompatible enum type",
                        ));
                    }
                };
                if payload.case != case || payload.fields.len() != targets.len() {
                    return Err(InterpreterError::new(
                        "MIR payload binding does not match the active enum case",
                    ));
                }
                let values = payload.fields.clone();
                if matches!(mode, mir::MatchBindingMode::ConsumedArm) {
                    for (index, field) in field_types.iter().enumerate() {
                        if field.has_move_ownership() {
                            payload.moved_fields[index] = true;
                        }
                    }
                }
                let source_place = self.place_for_local(source)?;
                for (index, ((target, value), field)) in
                    targets.into_iter().zip(values).zip(field_types).enumerate()
                {
                    let origin = if !matches!(mode, mir::MatchBindingMode::ConsumedArm)
                        && field.has_move_ownership()
                    {
                        let projection = PayloadProjection {
                            parent: source_place.payload_projection,
                            ty,
                            case,
                            field: index,
                        };
                        // Intern only layout paths, never runtime owners. Nested inline
                        // enum layouts are finite, and repeated bindings reuse the path.
                        let index = self
                            .payload_projections
                            .iter()
                            .position(|candidate| *candidate == projection)
                            .unwrap_or_else(|| {
                                let index = self.payload_projections.len();
                                self.payload_projections.push(projection);
                                index
                            });
                        Some(InterpreterPlace {
                            ty: field,
                            payload_projection: Some(index),
                            ..source_place
                        })
                    } else {
                        None
                    };
                    self.assign_result_origin(function, target, origin)?;
                    if !matches!(mode, mir::MatchBindingMode::GuardView)
                        && !field.has_move_ownership()
                    {
                        inline_value::retain_owned_claims(&mut self.cancellation_states, &value)?;
                    }
                    assign_local(
                        self.program,
                        &function.locals,
                        &mut self.current_frame_mut()?.locals,
                        target,
                        value,
                    )?;
                }
            }
            mir::Statement::MatchResultPlan { .. } => {}
            mir::Statement::ControlFlowPlan(_) => {}
            mir::Statement::AssignLocalGroup { targets, value } => {
                for target in &targets {
                    self.queue_assignment_origin(function, *target, &value)?;
                }
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AssignGroup(targets));
                frame.tasks.push(EvaluationTask::Rvalue(value));
            }
            mir::Statement::AssignLocal { target, value } => {
                let definition = local_in(function, target)?;
                self.queue_assignment_origin(function, target, &value)?;
                match (definition.ty, value) {
                    (
                        mir::Type::ForeignAggregate(_) | mir::Type::NullableForeignAggregate(_),
                        value,
                    ) => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::Rvalue(value));
                    }
                    (mir::Type::String, mir::Rvalue::String(expression)) => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::String(expression));
                    }
                    (mir::Type::String, _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR string local local{} received a non-string value",
                            target.0
                        )));
                    }
                    (mir::Type::NullableString, mir::Rvalue::NullableString(expression)) => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::NullableString(expression));
                    }
                    (mir::Type::NullableString, _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR nullable-string local local{} received another value type",
                            target.0
                        )));
                    }
                    (mir::Type::Mixed, mir::Rvalue::Mixed(expression)) => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::Mixed(expression));
                    }
                    (mir::Type::Mixed, _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR mixed local local{} received another value type",
                            target.0
                        )));
                    }
                    (mir::Type::NullableMixed, mir::Rvalue::NullableMixed(expression)) => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::NullableMixed(expression));
                    }
                    (mir::Type::NullableMixed, _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR nullable-mixed local local{} received another value type",
                            target.0
                        )));
                    }
                    (mir::Type::Interface(_), mir::Rvalue::Interface(expression)) => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::Error(expression));
                    }
                    (mir::Type::Interface(_), _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR Error local local{} received another value type",
                            target.0
                        )));
                    }
                    (
                        mir::Type::NullableInterface(_),
                        mir::Rvalue::NullableInterface(expression),
                    ) => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::NullableError(expression));
                    }
                    (mir::Type::NullableInterface(_), _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR nullable Error local local{} received another value type",
                            target.0
                        )));
                    }
                    (
                        mir::Type::NullableScalar(expected),
                        mir::Rvalue::NullableScalar(expression),
                    ) if expression.ty() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::NullableScalar(expression));
                    }
                    (mir::Type::NullableScalar(_), _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR nullable scalar local local{} received another value type",
                            target.0
                        )));
                    }
                    (mir::Type::Scalar(expected), mir::Rvalue::Value(expression)) => {
                        if expression.ty() != expected {
                            return Err(InterpreterError::new(format!(
                                "MIR scalar local local{} has type {expected}, but its rvalue has type {}",
                                target.0,
                                expression.ty()
                            )));
                        }
                        self.queue_value_assignment(target, expression)?;
                    }
                    (mir::Type::Scalar(_), _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR scalar local local{} received a string value",
                            target.0
                        )));
                    }
                    (mir::Type::Class(expected), mir::Rvalue::Class(expression))
                        if expression.class() == expected =>
                    {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::Class(expression));
                    }
                    (
                        mir::Type::NullableClass(expected),
                        mir::Rvalue::NullableClass(expression),
                    ) if expression.class() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::NullableClass(expression));
                    }
                    (mir::Type::NullableClass(_), _) => {
                        return Err(InterpreterError::new(format!(
                            "MIR nullable class local local{} received another value type",
                            target.0
                        )));
                    }
                    (mir::Type::Class(_), _) => {
                        return Err(InterpreterError::new(
                            "MIR class local received a non-class value",
                        ));
                    }
                    (
                        mir::Type::SharedReference(expected),
                        mir::Rvalue::SharedReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::SharedReference(expression));
                    }
                    (
                        mir::Type::WeakReference(expected),
                        mir::Rvalue::WeakReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::WeakReference(expression));
                    }
                    (
                        mir::Type::NullableSharedReference(expected),
                        mir::Rvalue::NullableSharedReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableSharedReference(expression));
                    }
                    (
                        mir::Type::NullableWeakReference(expected),
                        mir::Rvalue::NullableWeakReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableWeakReference(expression));
                    }
                    (
                        mir::Type::WritableSharedReference(expected),
                        mir::Rvalue::WritableSharedReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::WritableSharedReference(expression));
                    }
                    (
                        mir::Type::WritableWeakReference(expected),
                        mir::Rvalue::WritableWeakReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::WritableWeakReference(expression));
                    }
                    (
                        mir::Type::NullableWritableSharedReference(expected),
                        mir::Rvalue::NullableWritableSharedReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableWritableSharedReference(expression));
                    }
                    (
                        mir::Type::NullableWritableWeakReference(expected),
                        mir::Rvalue::NullableWritableWeakReference(expression),
                    ) if expression.payload() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableWritableWeakReference(expression));
                    }
                    (
                        mir::Type::ReadonlySharedReferenceAccess(expected),
                        mir::Rvalue::SharedReferenceAccess(expression),
                    ) if expression.payload() == expected && !expression.writable() => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::SharedReferenceAccess(expression));
                    }
                    (
                        mir::Type::WritableSharedReferenceAccess(expected),
                        mir::Rvalue::SharedReferenceAccess(expression),
                    ) if expression.payload() == expected && expression.writable() => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::SharedReferenceAccess(expression));
                    }
                    (
                        mir::Type::NullableReadonlySharedReferenceAccess(expected),
                        mir::Rvalue::NullableSharedReferenceAccess(expression),
                    ) if expression.payload() == expected && !expression.writable() => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableSharedReferenceAccess(expression));
                    }
                    (
                        mir::Type::NullableWritableSharedReferenceAccess(expected),
                        mir::Rvalue::NullableSharedReferenceAccess(expression),
                    ) if expression.payload() == expected && expression.writable() => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableSharedReferenceAccess(expression));
                    }
                    (
                        mir::Type::SharedReference(_)
                        | mir::Type::WeakReference(_)
                        | mir::Type::NullableSharedReference(_)
                        | mir::Type::NullableWeakReference(_)
                        | mir::Type::WritableSharedReference(_)
                        | mir::Type::WritableWeakReference(_)
                        | mir::Type::NullableWritableSharedReference(_)
                        | mir::Type::NullableWritableWeakReference(_)
                        | mir::Type::ReadonlySharedReferenceAccess(_)
                        | mir::Type::WritableSharedReferenceAccess(_)
                        | mir::Type::NullableReadonlySharedReferenceAccess(_)
                        | mir::Type::NullableWritableSharedReferenceAccess(_),
                        _,
                    ) => {
                        return Err(InterpreterError::new(
                            "MIR shared-handle local received another value type",
                        ));
                    }
                    (mir::Type::Collection(expected), mir::Rvalue::Collection(expression))
                        if expression.collection() == expected =>
                    {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::Collection(expression));
                    }
                    (mir::Type::Collection(_), _) => {
                        return Err(InterpreterError::new(
                            "MIR collection local received a non-collection value",
                        ));
                    }
                    (ty @ (mir::Type::Region(_) | mir::Type::NullableRegion(_)), value) => {
                        if value.ty() != ty {
                            return Err(InterpreterError::new(
                                "MIR region local received another value type",
                            ));
                        }
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::Rvalue(value));
                    }
                    (
                        mir::Type::NullableCollection(expected),
                        mir::Rvalue::NullableCollection(expression),
                    ) if expression.collection() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableCollection(expression));
                    }
                    (mir::Type::NullableCollection(_), _) => {
                        return Err(InterpreterError::new(
                            "MIR nullable-collection local received another value type",
                        ));
                    }
                    (mir::Type::PayloadEnum(expected), mir::Rvalue::PayloadEnum(expression))
                        if expression.ty() == expected =>
                    {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::PayloadEnum(expression));
                    }
                    (
                        mir::Type::NullablePayloadEnum(expected),
                        mir::Rvalue::NullablePayloadEnum(expression),
                    ) if expression.ty() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullablePayloadEnum(expression));
                    }
                    (mir::Type::PayloadEnum(_) | mir::Type::NullablePayloadEnum(_), _) => {
                        return Err(InterpreterError::new(
                            "MIR payload enum local received another value type",
                        ));
                    }
                    (mir::Type::Function(expected), mir::Rvalue::Function(expression))
                        if expression.function_type() == expected =>
                    {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame.tasks.push(EvaluationTask::Function(expression));
                    }
                    (
                        mir::Type::NullableFunction(expected),
                        mir::Rvalue::NullableFunction(expression),
                    ) if expression.function_type() == expected => {
                        let frame = self.current_frame_mut()?;
                        frame.tasks.push(EvaluationTask::Assign(target));
                        frame
                            .tasks
                            .push(EvaluationTask::NullableFunction(expression));
                    }
                    (mir::Type::Function(_) | mir::Type::NullableFunction(_), _) => {
                        return Err(InterpreterError::new(
                            "MIR function-value local received another value type",
                        ));
                    }
                    (mir::Type::ClosureEnvironment(_), _) => {
                        return Err(InterpreterError::new(
                            "MIR closure environment may only be bound as a hidden parameter",
                        ));
                    }
                }
            }
            mir::Statement::EchoStringLiteral(value) => {
                self.stdout.extend_from_slice(value.as_bytes());
            }
            mir::Statement::EchoString(expression) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::Echo);
                frame.tasks.push(EvaluationTask::String(expression));
            }
            mir::Statement::CallVoid {
                function,
                args,
                span,
            } => {
                self.queue_call(function, args, ReturnExpectation::Void, span)?;
            }
            mir::Statement::CallBorrowed {
                function,
                args,
                span,
            } => {
                let callee = function_in(self.program, function)?;
                let mir::ReturnType::Value(return_type) = callee.return_type else {
                    return Err(InterpreterError::new(
                        "MIR borrowed call targeted a void function",
                    ));
                };
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Discard(return_type),
                    span,
                )?;
            }
            mir::Statement::CallNullSafe {
                object,
                function,
                args,
                span,
            } => {
                self.set_active_panic_site(span)?;
                let owned_receiver = object.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullSafeStatementCall {
                        function,
                        args,
                        owned_receiver,
                        call_site: span,
                    });
                frame.tasks.push(EvaluationTask::NullableClass(object));
            }
            mir::Statement::Printf(format) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::Echo);
                frame.tasks.push(EvaluationTask::Format(format));
            }
            mir::Statement::WriteStderr(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::WriteStderr);
                frame.tasks.push(EvaluationTask::String(value));
            }
            mir::Statement::AssignProperty {
                object,
                property,
                value,
                kind,
                ..
            } => {
                if class_in(self.program, property.class)?.properties[property.index]
                    .stores_retained_place()
                {
                    self.bind_retained_property(object, property, &value)?;
                } else {
                    let frame = self.current_frame_mut()?;
                    frame.tasks.push(EvaluationTask::AssignProperty {
                        object,
                        property,
                        kind,
                    });
                    frame.tasks.push(EvaluationTask::Rvalue(value));
                }
            }
            mir::Statement::AssignStatic { target, value } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AssignStatic(target));
                frame.tasks.push(EvaluationTask::Rvalue(value));
            }
            mir::Statement::DropClass {
                local,
                runs_destructor: true,
                ..
            } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropClass(local));
            }
            mir::Statement::DropClass {
                local,
                class,
                runs_destructor: false,
            } => {
                let value = self.current_frame_mut()?.locals[local.0].take();
                if let Some(LocalValue::Class { object, .. }) = value {
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FreeObject { object, class });
                    frame
                        .tasks
                        .push(EvaluationTask::DropObjectProperties { object, class });
                }
            }
            mir::Statement::CleanupConstructorPhase { object, class } => {
                let LocalValue::Class { object, .. } =
                    read_local(&self.current_frame()?.locals, object)?
                else {
                    return Err(InterpreterError::new(
                        "constructor cleanup receiver is not a class value",
                    ));
                };
                let object = *object;
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropObjectProperties { object, class });
            }
            mir::Statement::DropSharedReference { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropShared(local));
            }
            mir::Statement::DropWeakReference { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropWeak(local));
            }
            mir::Statement::DropWritableSharedReference { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropWritableShared(local));
            }
            mir::Statement::DropWritableWeakReference { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropWritableWeak(local));
            }
            mir::Statement::DropSharedReferenceAccess { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropSharedAccess(local));
            }
            mir::Statement::DropString { local } => {
                let value = self
                    .current_frame_mut()?
                    .locals
                    .get_mut(local.0)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        InterpreterError::new(format!(
                            "string temporary local{} was dropped before initialization",
                            local.0
                        ))
                    })?;
                if !matches!(value, LocalValue::String(_) | LocalValue::NullableString(_)) {
                    return Err(InterpreterError::new(
                        "string drop references a non-string local",
                    ));
                }
            }
            mir::Statement::DropMixed { local } => {
                self.drop_mixed_local(local)?;
            }
            mir::Statement::EnsureErrorOrigin { error, origin } => {
                let value = self.error_local(error)?;
                let object = self.heap.get_mut(&value.object).ok_or_else(|| {
                    InterpreterError::new("MIR Error carrier references a freed object")
                })?;
                object.error_origin.get_or_insert(origin);
            }
            mir::Statement::ExtractErrorObject {
                target,
                error,
                descriptor,
            } => {
                let value = self.take_error_local(error)?;
                let actual_class = self.interface_class(value)?;
                let target_class = self.error_descriptor(descriptor)?.class;
                if !class_is_subtype(self.program, actual_class, target_class) {
                    return Err(InterpreterError::new(
                        "MIR catch extracted an Error outside its class hierarchy",
                    ));
                }
                let function = function_in(self.program, self.current_frame()?.function)?;
                let old = assign_local(
                    self.program,
                    &function.locals,
                    &mut self.current_frame_mut()?.locals,
                    target,
                    LocalValue::Class {
                        object: value.object,
                        class: actual_class,
                    },
                )?;
                if old.is_some() {
                    return Err(InterpreterError::new(
                        "MIR exact catch initialized an occupied binding",
                    ));
                }
            }
            mir::Statement::TakeProperty {
                target,
                object,
                property,
            } => {
                let LocalValue::Class { object, .. } =
                    read_local(&self.current_frame()?.locals, object)?
                else {
                    return Err(InterpreterError::new(
                        "MIR property take receiver is not a class value",
                    ));
                };
                let object = *object;
                let value = self
                    .heap
                    .get_mut(&object)
                    .ok_or_else(|| InterpreterError::new("MIR property take uses a freed object"))?
                    .properties
                    .get_mut(property.index)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        InterpreterError::new("MIR property take found a vacated field")
                    })?;
                let function = function_in(self.program, self.current_frame()?.function)?;
                let old = assign_local(
                    self.program,
                    &function.locals,
                    &mut self.current_frame_mut()?.locals,
                    target,
                    value,
                )?;
                if old.is_some() {
                    return Err(InterpreterError::new(
                        "MIR property take initialized an occupied binding",
                    ));
                }
            }
            mir::Statement::DropError { local } => {
                self.drop_error_local(local)?;
            }
            mir::Statement::CollectionAdd {
                span,
                collection,
                value,
                index,
                op,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionAdd {
                    collection,
                    op,
                    has_index: index.is_some(),
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(span));
                frame.tasks.push(EvaluationTask::Rvalue(value));
                if let Some(index) = index {
                    frame.tasks.push(EvaluationTask::Rvalue(index));
                }
            }
            mir::Statement::CollectionSet {
                index_span,
                collection,
                key,
                value,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionSet(collection));
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(value));
                frame.tasks.push(EvaluationTask::Rvalue(key));
            }
            mir::Statement::CoreCollection {
                collection,
                operation,
            } => {
                if let Some(code) = self.core_collection_operation(collection, operation)? {
                    return self.runtime_panic_step(code);
                }
            }
            mir::Statement::AssignCollectionIndex {
                index_span,
                positional,
                collection,
                index,
                value,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AssignCollectionIndex(
                    collection, positional,
                ));
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(value));
                frame.tasks.push(EvaluationTask::Rvalue(index));
            }
            mir::Statement::CollectionClear { collection, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::CollectionClear(collection));
            }
            mir::Statement::DropCollection { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropCollection(local));
            }
            mir::Statement::DropPayloadEnum { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropPayloadEnum(local));
            }
            mir::Statement::DropInlineValue { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropInlineValue(local));
            }
            mir::Statement::DropFunction { local, .. } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::DropFunction(local));
            }
            mir::Statement::Pointer {
                target,
                operation,
                span,
            } => return self.execute_host_pointer(target, operation, span),
            mir::Statement::ForeignCall { .. } => {
                return Err(InterpreterError::new(
                    "the interpreter runs foreign calls through the native companion library",
                ));
            }
            mir::Statement::ForeignField {
                aggregate,
                offset,
                access,
                span,
            } => return self.execute_foreign_field(aggregate, offset, access, span),
            mir::Statement::HostRecord { .. }
            | mir::Statement::RegionSlot { .. }
            | mir::Statement::CallHost { .. } => {
                return Err(InterpreterError::new(
                    "companion entry statements run only in the native companion library",
                ));
            }
        }
        Ok(StepOutcome::Continue)
    }

    fn execute_terminator(
        &mut self,
        function: &mir::Function,
        terminator: mir::Terminator,
    ) -> Result<StepOutcome, InterpreterError> {
        match terminator {
            mir::Terminator::Return(operand) => {
                let mir::ReturnType::Value(expected) = function.return_type else {
                    return Err(InterpreterError::new(format!(
                        "MIR void function {} returned a scalar value",
                        function.name
                    )));
                };
                if operand.ty() != expected {
                    return Err(InterpreterError::new(format!(
                        "MIR function {} returns {expected}, but its return expression has type {}",
                        function.name,
                        operand.ty()
                    )));
                }
                let place = if expected.borrows_returned_value(function.return_borrow) {
                    self.argument_place(&operand)?
                } else {
                    None
                };
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ReturnValue {
                    ty: expected,
                    place,
                });
                frame.tasks.push(EvaluationTask::CleanupFrame);
                frame.tasks.push(EvaluationTask::FinishStatement);
                frame.tasks.push(EvaluationTask::Rvalue(operand));
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::ReturnVoid => {
                if function.return_type != mir::ReturnType::Void {
                    return Err(InterpreterError::new(format!(
                        "MIR int function {} returned void",
                        function.name
                    )));
                }
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ReturnVoid);
                frame.tasks.push(EvaluationTask::CleanupFrame);
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::Panic { message, span } => {
                self.set_active_panic_site(span)?;
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::PanicString(span));
                frame.tasks.push(EvaluationTask::String(message));
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::Unreachable => Err(InterpreterError::new(format!(
                "MIR reached an unreachable block in function {}",
                function.name
            ))),
            mir::Terminator::Jump(target) => {
                self.move_to_block(function, target)?;
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::Branch {
                condition,
                then_block,
                else_block,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::Branch {
                    then_block,
                    else_block,
                });
                frame.tasks.push(EvaluationTask::FinishStatement);
                frame.tasks.push(EvaluationTask::Bool(condition));
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::CheckedCall {
                function,
                args,
                result,
                error,
                success,
                failure,
                span,
            } => {
                self.set_active_panic_site(span)?;
                let callee = function_in(self.program, function)?;
                let temporary_arg_drops =
                    temporary_argument_drop_order(&args, callee, 0, |_| false)?;
                let argument_places = self.direct_call_argument_places(callee, &args, 0)?;
                let continuation = CheckedContinuation::Call {
                    result,
                    error,
                    success,
                    failure,
                };
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishStatement);
                frame.tasks.push(EvaluationTask::InvokeChecked {
                    function,
                    argument_count: args.len(),
                    argument_places,
                    continuation,
                    temporary_arg_drops,
                    call_site: span,
                });
                for argument in args.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::Rvalue(argument));
                }
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::IndirectCall {
                callee,
                function_type,
                invocation_mode,
                args,
                result,
                continuation,
                span,
            } => {
                self.set_active_panic_site(span)?;
                let argument_places = self.indirect_call_argument_places(function_type, &args)?;
                let interface_entry = self.interface_call_entry(&callee)?;
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishStatement);
                frame.tasks.push(EvaluationTask::InvokeIndirect {
                    interface_entry,
                    function_type,
                    invocation_mode,
                    argument_count: args.len(),
                    argument_places,
                    result,
                    continuation,
                    call_site: span,
                });
                for argument in args.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::Rvalue(argument));
                }
                if let mir::IndirectCallee::Closure(callee) = callee {
                    frame.tasks.push(EvaluationTask::Function(callee));
                }
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::CheckedIndirectCall {
                callee,
                function_type,
                invocation_mode,
                args,
                result,
                error,
                success,
                failure,
                span,
            } => {
                self.set_active_panic_site(span)?;
                let argument_places = self.indirect_call_argument_places(function_type, &args)?;
                let interface_entry = self.interface_call_entry(&callee)?;
                let continuation = CheckedContinuation::Indirect {
                    result,
                    error,
                    success,
                    failure,
                };
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishStatement);
                frame.tasks.push(EvaluationTask::InvokeCheckedIndirect {
                    interface_entry,
                    function_type,
                    invocation_mode,
                    argument_count: args.len(),
                    argument_places,
                    continuation,
                    call_site: span,
                });
                for argument in args.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::Rvalue(argument));
                }
                if let mir::IndirectCallee::Closure(callee) = callee {
                    frame.tasks.push(EvaluationTask::Function(callee));
                }
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::CheckedConstruct {
                class,
                properties,
                constructor,
                args,
                result,
                error,
                success,
                failure,
                span,
            } => {
                self.set_active_panic_site(span)?;
                let definition = function_in(self.program, constructor)?;
                let temporary_arg_drops =
                    temporary_argument_drop_order(&args, definition, 1, |index| {
                        properties.iter().any(|property| {
                            matches!(
                                property.source,
                                mir::PropertyValueSource::ConstructorArgument(argument)
                                    if argument == index
                            )
                        })
                    })?;
                let argument_places = self.direct_call_argument_places(definition, &args, 1)?;
                let property_expression_count = properties
                    .iter()
                    .filter(|property| {
                        matches!(property.source, mir::PropertyValueSource::Expression(_))
                    })
                    .count();
                let checked = CheckedConstruction {
                    result,
                    error,
                    success,
                    failure,
                    call_site: span,
                };
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishStatement);
                frame.tasks.push(EvaluationTask::BuildClassNew {
                    class,
                    properties: properties.clone(),
                    constructor: Some(constructor),
                    argument_count: args.len(),
                    argument_places,
                    property_expression_count,
                    temporary_arg_drops,
                    checked: Some(checked),
                    call_site: span,
                });
                for argument in args.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::Rvalue(argument));
                }
                for property in properties.into_iter().rev() {
                    if let mir::PropertyValueSource::Expression(value) = property.source {
                        frame.tasks.push(EvaluationTask::Rvalue(value));
                    }
                }
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::CheckedCancellationRequest {
                source,
                error,
                success,
                failure,
                span,
                ..
            } => {
                self.set_active_panic_site(span)?;
                self.execute_cancellation_request(source, error, success, failure)
            }
            mir::Terminator::CheckedDeadlineFromNow {
                duration,
                result,
                error,
                success,
                failure,
                span,
            } => {
                self.set_active_panic_site(span)?;
                self.execute_deadline_from_now(duration, result, error, success, failure)
            }
            mir::Terminator::CheckedIo {
                operation,
                result,
                error,
                success,
                failure,
                span,
            } => {
                self.set_active_panic_site(span)?;
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishStatement);
                frame.tasks.push(EvaluationTask::FinishCheckedIo {
                    operation: operation.clone(),
                    result,
                    error,
                    success,
                    failure,
                    span,
                });
                match operation {
                    mir::CheckedIoOperation::OpenOwnedFile { path, .. } => {
                        frame.tasks.push(EvaluationTask::String(path));
                    }
                    mir::CheckedIoOperation::NewReadinessSet { .. }
                    | mir::CheckedIoOperation::BeginTransferGroup { .. }
                    | mir::CheckedIoOperation::ObserveTransferGroup { .. }
                    | mir::CheckedIoOperation::ConfigureTransferPlan { .. }
                    | mir::CheckedIoOperation::WatchTransferPlan { .. }
                    | mir::CheckedIoOperation::TransferPlanKey { .. }
                    | mir::CheckedIoOperation::TransferGroupReadRegion { .. }
                    | mir::CheckedIoOperation::ResubmitTransfer { .. }
                    | mir::CheckedIoOperation::ResubmitWatch { .. }
                    | mir::CheckedIoOperation::RegisterReadinessStream { .. }
                    | mir::CheckedIoOperation::UnregisterReadinessStream { .. }
                    | mir::CheckedIoOperation::BorrowReadinessStream { .. }
                    | mir::CheckedIoOperation::PendingRequestOutcome { .. }
                    | mir::CheckedIoOperation::ReadOwnedFile { .. }
                    | mir::CheckedIoOperation::WriteOwnedFile { .. }
                    | mir::CheckedIoOperation::TransferStandardBytes { .. }
                    | mir::CheckedIoOperation::PreparePendingFile { .. }
                    | mir::CheckedIoOperation::PreparePendingStandard { .. }
                    | mir::CheckedIoOperation::CloseOwnedFile { .. } => {}
                    mir::CheckedIoOperation::ControlOwnedFile { .. }
                    | mir::CheckedIoOperation::Process { .. } => {}
                    mir::CheckedIoOperation::ReadLine { prompt } => {
                        frame.tasks.push(EvaluationTask::String(prompt));
                    }
                    mir::CheckedIoOperation::ReadFile { path, .. } => {
                        frame.tasks.push(EvaluationTask::String(path));
                    }
                    mir::CheckedIoOperation::ReadStdinBytes => {}
                    mir::CheckedIoOperation::WriteFile { path, contents, .. } => {
                        match contents {
                            mir::IoContents::String(value) => {
                                frame.tasks.push(EvaluationTask::String(value));
                            }
                            mir::IoContents::Format(value) => {
                                frame.tasks.push(EvaluationTask::Format(value));
                            }
                            mir::IoContents::Bytes(_) => {}
                        }
                        frame.tasks.push(EvaluationTask::String(path));
                    }
                    mir::CheckedIoOperation::WriteStream { contents, .. } => match contents {
                        mir::IoContents::String(value) => {
                            frame.tasks.push(EvaluationTask::String(value));
                        }
                        mir::IoContents::Format(value) => {
                            frame.tasks.push(EvaluationTask::Format(value));
                        }
                        mir::IoContents::Bytes(_) => {}
                    },
                }
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::ErrorSwitch {
                error,
                cases,
                fallback,
            } => {
                let descriptor = self.interface_error_metadata(self.error_local(error)?)?.id;
                let target = cases
                    .into_iter()
                    .find_map(|(candidate, target)| (candidate == descriptor).then_some(target))
                    .unwrap_or(fallback);
                self.move_to_block(function, target)?;
                Ok(StepOutcome::Continue)
            }
            mir::Terminator::PropagateError { error } => {
                let value = self.take_error_local(error)?;
                self.complete_frame(FunctionOutcome::CheckedError(value))
            }
        }
    }

    fn execute_task(&mut self, task: EvaluationTask) -> Result<StepOutcome, InterpreterError> {
        // Evaluation carries a value and, for a borrow, its exact storage. A
        // call may select that storage at runtime, so reconstructing it from
        // the syntactic return-borrow root would lose child/property aliases.
        let expression = match &task {
            EvaluationTask::ByteRegion(byte_region::Task::Value(value)) => {
                Some(mir::Rvalue::Region(value.clone()))
            }
            EvaluationTask::ByteRegion(byte_region::Task::Nullable(value)) => {
                Some(mir::Rvalue::NullableRegion(value.clone()))
            }
            EvaluationTask::Mixed(value) => Some(mir::Rvalue::Mixed(value.clone())),
            EvaluationTask::NullableMixed(value) => Some(mir::Rvalue::NullableMixed(value.clone())),
            EvaluationTask::Error(value) => Some(mir::Rvalue::Interface(value.clone())),
            EvaluationTask::NullableError(value) => {
                Some(mir::Rvalue::NullableInterface(value.clone()))
            }
            EvaluationTask::Class(value) => Some(mir::Rvalue::Class(value.clone())),
            EvaluationTask::NullableClass(value) => Some(mir::Rvalue::NullableClass(value.clone())),
            EvaluationTask::Collection(value) => Some(mir::Rvalue::Collection(value.clone())),
            EvaluationTask::NullableCollection(value) => {
                Some(mir::Rvalue::NullableCollection(value.clone()))
            }
            EvaluationTask::PayloadEnum(value) => Some(mir::Rvalue::PayloadEnum(value.clone())),
            EvaluationTask::NullablePayloadEnum(value) => {
                Some(mir::Rvalue::NullablePayloadEnum(value.clone()))
            }
            EvaluationTask::Function(value) => Some(mir::Rvalue::Function(value.clone())),
            EvaluationTask::NullableFunction(value) => {
                Some(mir::Rvalue::NullableFunction(value.clone()))
            }
            EvaluationTask::SharedReference(value) => {
                Some(mir::Rvalue::SharedReference(value.clone()))
            }
            EvaluationTask::WeakReference(value) => Some(mir::Rvalue::WeakReference(value.clone())),
            EvaluationTask::NullableSharedReference(value) => {
                Some(mir::Rvalue::NullableSharedReference(value.clone()))
            }
            EvaluationTask::NullableWeakReference(value) => {
                Some(mir::Rvalue::NullableWeakReference(value.clone()))
            }
            EvaluationTask::WritableSharedReference(value) => {
                Some(mir::Rvalue::WritableSharedReference(value.clone()))
            }
            EvaluationTask::WritableWeakReference(value) => {
                Some(mir::Rvalue::WritableWeakReference(value.clone()))
            }
            EvaluationTask::NullableWritableSharedReference(value) => {
                Some(mir::Rvalue::NullableWritableSharedReference(value.clone()))
            }
            EvaluationTask::NullableWritableWeakReference(value) => {
                Some(mir::Rvalue::NullableWritableWeakReference(value.clone()))
            }
            EvaluationTask::SharedReferenceAccess(value) => {
                Some(mir::Rvalue::SharedReferenceAccess(value.clone()))
            }
            EvaluationTask::NullableSharedReferenceAccess(value) => {
                Some(mir::Rvalue::NullableSharedReferenceAccess(value.clone()))
            }
            _ => None,
        };
        if let Some(expression) = expression.filter(mir::Rvalue::borrows_move_value) {
            if let Some(place) = self.argument_place(&expression)? {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::SetResultPlace(place));
            }
        }
        // These tasks only change a view or select one coalesce operand. If
        // coalescing schedules the right operand, the stack shrinks and its
        // later evaluation supplies its own place instead of inheriting left.
        let preserves_place = matches!(
            &task,
            EvaluationTask::ByteRegion(
                byte_region::Task::Wrap
                    | byte_region::Task::AssumePresent
                    | byte_region::Task::Coalesce(_)
            ) | EvaluationTask::Inline(
                inline_value::Task::CheckType(_)
                    | inline_value::Task::Coalesce { .. }
                    | inline_value::Task::Claim {
                        mode: mir::InlineValueUseMode::Borrow,
                        ..
                    }
                    | inline_value::Task::NullableClaim {
                        mode: mir::InlineValueUseMode::Borrow,
                        ..
                    }
            ) | EvaluationTask::BuildNullableClassSome(_)
                | EvaluationTask::BuildInterface(_)
                | EvaluationTask::BuildValueInterface(_)
                | EvaluationTask::BuildNullableErrorSome(_)
                | EvaluationTask::ConvertInterfaceView { .. }
                | EvaluationTask::BuildNullableMixedSome
                | EvaluationTask::WrapNullable(_)
                | EvaluationTask::BuildNullableSharedSome(_)
                | EvaluationTask::BuildNullableWeakSome(_)
                | EvaluationTask::BuildNullableWritableSharedSome(_)
                | EvaluationTask::BuildNullableWritableWeakSome(_)
                | EvaluationTask::BuildNullableFunctionSome(_)
                | EvaluationTask::AssumeNullableFunctionPresent(_)
                | EvaluationTask::BuildNullablePayloadEnumSome(_)
                | EvaluationTask::BuildNullableCollectionSome(_)
                | EvaluationTask::AfterPayloadEnumCoalesce { .. }
                | EvaluationTask::AfterNullablePayloadEnumCoalesce { .. }
                | EvaluationTask::FinishNullableCollectionCoalesce { .. }
                | EvaluationTask::AfterClassCoalesce { .. }
                | EvaluationTask::FinishClassCoalesceRight(_)
                | EvaluationTask::AfterNullableClassCoalesce { .. }
                | EvaluationTask::FinishNullableClassCoalesceRight(_)
                | EvaluationTask::AfterSharedCoalesce { .. }
                | EvaluationTask::FinishSharedCoalesceRight(_)
                | EvaluationTask::AfterNullableSharedCoalesce { .. }
                | EvaluationTask::FinishNullableSharedCoalesceRight(_)
                | EvaluationTask::AfterWeakCoalesce { .. }
                | EvaluationTask::FinishWeakCoalesceRight(_)
                | EvaluationTask::AfterNullableWeakCoalesce { .. }
                | EvaluationTask::FinishNullableWeakCoalesceRight(_)
                | EvaluationTask::AfterWritableSharedCoalesce { .. }
                | EvaluationTask::FinishWritableSharedCoalesceRight(_)
                | EvaluationTask::AfterNullableWritableSharedCoalesce { .. }
                | EvaluationTask::FinishNullableWritableSharedCoalesceRight(_)
                | EvaluationTask::AfterWritableWeakCoalesce { .. }
                | EvaluationTask::FinishWritableWeakCoalesceRight(_)
                | EvaluationTask::AfterNullableWritableWeakCoalesce { .. }
                | EvaluationTask::FinishNullableWritableWeakCoalesceRight(_)
                | EvaluationTask::AfterNullableMixedCoalesce {
                    left_ownership: mir::MixedOwnership::None,
                    ..
                }
                | EvaluationTask::OwnNullableMixed(mir::MixedOwnership::None)
        );
        let prior = if preserves_place {
            let frame = self.current_frame()?;
            frame
                .values
                .place()
                .map(|place| (frame.id, frame.values.len(), place))
        } else {
            None
        };
        let outcome = self.execute_task_inner(task)?;
        if let Some((id, len, place)) = prior {
            if let Some(frame) = self.frames.last_mut() {
                if frame.id == id && frame.values.len() == len {
                    frame.values.set_place(Some(place));
                }
            }
        }
        Ok(outcome)
    }

    fn execute_task_inner(
        &mut self,
        task: EvaluationTask,
    ) -> Result<StepOutcome, InterpreterError> {
        match task {
            EvaluationTask::ByteRegion(task) => return self.execute_region_task(task),
            EvaluationTask::ForeignAggregate(task) => {
                return self.execute_foreign_aggregate_task(task)
            }
            EvaluationTask::HostPointer(task) => return self.finish_host_pointer(task),
            EvaluationTask::Inline(task) => return self.execute_inline_task(task),
            EvaluationTask::SetPanicSite(span) => self.set_active_panic_site(span)?,
            EvaluationTask::SetResultPlace(place) => {
                self.current_frame_mut()?.values.set_place(Some(place))
            }
            EvaluationTask::Rvalue(expression) => match expression {
                mir::Rvalue::Region(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::Value(value))),
                mir::Rvalue::NullableRegion(value) => {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::ByteRegion(byte_region::Task::Nullable(
                            value,
                        )))
                }
                mir::Rvalue::Value(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::Value(value)),
                mir::Rvalue::String(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::String(value)),
                mir::Rvalue::Mixed(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::Mixed(value)),
                mir::Rvalue::NullableScalar(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableScalar(value)),
                mir::Rvalue::NullableString(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableString(value)),
                mir::Rvalue::NullableMixed(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableMixed(value)),
                mir::Rvalue::Interface(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::Error(value)),
                mir::Rvalue::NullableInterface(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableError(value)),
                mir::Rvalue::Class(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::Class(value)),
                mir::Rvalue::NullableClass(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableClass(value)),
                mir::Rvalue::SharedReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::SharedReference(value)),
                mir::Rvalue::WeakReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::WeakReference(value)),
                mir::Rvalue::NullableSharedReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableSharedReference(value)),
                mir::Rvalue::NullableWeakReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableWeakReference(value)),
                mir::Rvalue::WritableSharedReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::WritableSharedReference(value)),
                mir::Rvalue::WritableWeakReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::WritableWeakReference(value)),
                mir::Rvalue::NullableWritableSharedReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReference(value)),
                mir::Rvalue::NullableWritableWeakReference(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableWritableWeakReference(value)),
                mir::Rvalue::SharedReferenceAccess(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::SharedReferenceAccess(value)),
                mir::Rvalue::NullableSharedReferenceAccess(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableSharedReferenceAccess(value)),
                mir::Rvalue::Collection(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::Collection(value)),
                mir::Rvalue::NullableCollection(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableCollection(value)),
                mir::Rvalue::PayloadEnum(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::PayloadEnum(value)),
                mir::Rvalue::NullablePayloadEnum(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullablePayloadEnum(value)),
                mir::Rvalue::Function(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::Function(value)),
                mir::Rvalue::NullableFunction(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::NullableFunction(value)),
                mir::Rvalue::ForeignAggregate(value) => {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::ForeignAggregate(
                            foreign_aggregate::Task::Value(value),
                        ))
                }
                mir::Rvalue::NullableForeignAggregate(value) => self
                    .current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::ForeignAggregate(
                        foreign_aggregate::Task::Nullable(value),
                    )),
            },
            EvaluationTask::Value(expression) => match expression {
                mir::ValueExpression::Integer(value) => {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Integer(value));
                }
                mir::ValueExpression::Float(value) => {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Float(value));
                }
                mir::ValueExpression::Bool(value) => {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Bool(value));
                }
                mir::ValueExpression::Enum(value) => {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Enum(value));
                }
                mir::ValueExpression::Inline(value) => {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Inline(inline_value::Task::Value(value)));
                }
            },
            EvaluationTask::Enum(expression) => self.expand_enum_expression(expression)?,
            EvaluationTask::String(expression) => self.expand_string_expression(expression)?,
            EvaluationTask::Mixed(expression) => self.expand_mixed_expression(expression)?,
            EvaluationTask::NullableScalar(expression) => {
                self.expand_nullable_scalar_expression(expression)?
            }
            EvaluationTask::NullableString(expression) => {
                self.expand_nullable_string_expression(expression)?
            }
            EvaluationTask::NullableMixed(expression) => {
                self.expand_nullable_mixed_expression(expression)?
            }
            EvaluationTask::Error(expression) => self.expand_error_expression(expression)?,
            EvaluationTask::NullableError(expression) => {
                self.expand_nullable_error_expression(expression)?
            }
            EvaluationTask::Class(expression) => self.expand_class_expression(expression)?,
            EvaluationTask::NullableClass(expression) => {
                self.expand_nullable_class_expression(expression)?
            }
            EvaluationTask::SharedReference(expression) => {
                self.expand_shared_reference_expression(expression)?
            }
            EvaluationTask::WeakReference(expression) => {
                self.expand_weak_reference_expression(expression)?
            }
            EvaluationTask::NullableSharedReference(expression) => {
                self.expand_nullable_shared_reference_expression(expression)?
            }
            EvaluationTask::NullableWeakReference(expression) => {
                self.expand_nullable_weak_reference_expression(expression)?
            }
            EvaluationTask::WritableSharedReference(expression) => {
                self.expand_writable_shared_reference_expression(expression)?
            }
            EvaluationTask::WritableWeakReference(expression) => {
                self.expand_writable_weak_reference_expression(expression)?
            }
            EvaluationTask::NullableWritableSharedReference(expression) => {
                self.expand_nullable_writable_shared_reference_expression(expression)?
            }
            EvaluationTask::NullableWritableWeakReference(expression) => {
                self.expand_nullable_writable_weak_reference_expression(expression)?
            }
            EvaluationTask::SharedReferenceAccess(expression) => {
                self.expand_shared_reference_access_expression(expression)?
            }
            EvaluationTask::NullableSharedReferenceAccess(expression) => {
                self.expand_nullable_shared_reference_access_expression(expression)?
            }
            EvaluationTask::Function(expression) => self.expand_function_expression(expression)?,
            EvaluationTask::NullableFunction(expression) => {
                self.expand_nullable_function_expression(expression)?
            }
            EvaluationTask::FinishClosureCreate {
                function_type,
                descriptor,
                captures,
            } => {
                self.finish_closure_create(function_type, descriptor, captures)?;
            }
            EvaluationTask::BuildNullableFunctionSome(function_type) => {
                let value = self.pop_local_value()?;
                let LocalValue::Function(value) = value else {
                    return Err(InterpreterError::new(
                        "nullable function wrapper received another value type",
                    ));
                };
                if value.function_type != function_type {
                    return Err(InterpreterError::new(
                        "nullable function wrapper changed structural type",
                    ));
                }
                self.push_local_value(LocalValue::NullableFunction {
                    function_type,
                    value: Some(value),
                })?;
            }
            EvaluationTask::AssumeNullableFunctionPresent(function_type) => {
                let value = self.pop_local_value()?;
                let LocalValue::NullableFunction {
                    function_type: actual,
                    value: Some(value),
                } = value
                else {
                    return Err(InterpreterError::new(
                        "MIR assumed an absent nullable function was present",
                    ));
                };
                if actual != function_type {
                    return Err(InterpreterError::new(
                        "narrowed nullable function changed structural type",
                    ));
                }
                self.push_local_value(LocalValue::Function(value))?;
            }
            EvaluationTask::BuildSharedReference(class) => {
                let value = self.pop_local_value()?;
                if !local_value_matches_type(self.program, class.ty(), &value) {
                    return Err(InterpreterError::new(
                        "shared construction produced another payload type",
                    ));
                }
                let control = Rc::new(RefCell::new(SharedControlValue {
                    strong: 1,
                    weak: 0,
                    payload: Some(value),
                }));
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReference { control, class });
            }
            EvaluationTask::BuildNullableSharedSome(class) => {
                let value = self.pop_local_value()?;
                let LocalValue::SharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable shared construction received another value type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nullable shared construction changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference {
                        control: Some(control),
                        class,
                    });
            }
            EvaluationTask::BuildNullableWeakSome(class) => {
                let value = self.pop_local_value()?;
                let LocalValue::WeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable weak construction received another value type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nullable weak construction changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWeakReference {
                        control: Some(control),
                        class,
                    });
            }
            EvaluationTask::FinishSharedShare(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::SharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new("share received a non-strong handle"));
                };
                if actual != class {
                    return Err(InterpreterError::new("share changed payload class"));
                }
                let mut state = control.borrow_mut();
                state.strong = state
                    .strong
                    .checked_add(1)
                    .ok_or_else(|| InterpreterError::new("shared-reference count overflow"))?;
                drop(state);
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Shared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReference { control, class });
            }
            EvaluationTask::FinishWeakCreation(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::SharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "weak creation received a non-strong handle",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new("weak creation changed payload class"));
                }
                let mut state = control.borrow_mut();
                state.weak = state
                    .weak
                    .checked_add(1)
                    .ok_or_else(|| InterpreterError::new("weak-reference count overflow"))?;
                drop(state);
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Shared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WeakReference { control, class });
            }
            EvaluationTask::FinishWeakAcquire(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::WeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new("acquire received a non-weak handle"));
                };
                if actual != class {
                    return Err(InterpreterError::new("acquire changed payload class"));
                }
                let acquired = {
                    let mut state = control.borrow_mut();
                    if state.strong == 0 {
                        false
                    } else {
                        state.strong = state.strong.checked_add(1).ok_or_else(|| {
                            InterpreterError::new("shared-reference count overflow")
                        })?;
                        true
                    }
                };
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Weak(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference {
                        control: acquired.then_some(control),
                        class,
                    });
            }
            EvaluationTask::FinishNullSafeShare(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::NullableSharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "null-safe share received a non-nullable strong handle",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "null-safe share changed payload class",
                    ));
                }
                if let Some(control) = &control {
                    let mut state = control.borrow_mut();
                    state.strong = state
                        .strong
                        .checked_add(1)
                        .ok_or_else(|| InterpreterError::new("shared-reference count overflow"))?;
                }
                if drop_receiver {
                    if let Some(control) = &control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Shared(control.clone()));
                    }
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference { control, class });
            }
            EvaluationTask::FinishNullSafeWeakCreation(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::NullableSharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "null-safe weak creation received a non-nullable strong handle",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "null-safe weak creation changed payload class",
                    ));
                }
                if let Some(control) = &control {
                    let mut state = control.borrow_mut();
                    state.weak = state
                        .weak
                        .checked_add(1)
                        .ok_or_else(|| InterpreterError::new("weak-reference count overflow"))?;
                }
                if drop_receiver {
                    if let Some(control) = &control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Shared(control.clone()));
                    }
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWeakReference { control, class });
            }
            EvaluationTask::FinishNullSafeWeakAcquire(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::NullableWeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "null-safe acquire received a non-nullable weak handle",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "null-safe acquire changed payload class",
                    ));
                }
                let acquired = if let Some(control) = &control {
                    let mut state = control.borrow_mut();
                    if state.strong == 0 {
                        None
                    } else {
                        state.strong = state.strong.checked_add(1).ok_or_else(|| {
                            InterpreterError::new("shared-reference count overflow")
                        })?;
                        Some(control.clone())
                    }
                } else {
                    None
                };
                if drop_receiver {
                    if let Some(control) = &control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Weak(control.clone()));
                    }
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference {
                        control: acquired,
                        class,
                    });
            }
            EvaluationTask::FinishSharedPayload(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::SharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "payload projection received a non-strong handle",
                    ));
                };
                if actual != mir::SharedPayload::Class(class) {
                    return Err(InterpreterError::new(
                        "payload projection changed payload class",
                    ));
                }
                let payload =
                    control.borrow().payload.clone().ok_or_else(|| {
                        InterpreterError::new("strong handle has no live payload")
                    })?;
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Shared(control));
                }
                self.push_local_value(payload)?;
            }
            EvaluationTask::FinishNullableSharedPayload(class, drop_receiver) => {
                let value = self.pop_local_value()?;
                let LocalValue::NullableSharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable payload projection received another type",
                    ));
                };
                if actual != mir::SharedPayload::Class(class) {
                    return Err(InterpreterError::new(
                        "nullable payload projection changed payload class",
                    ));
                }
                let object = control
                    .as_ref()
                    .map(|control| match control.borrow().payload.as_ref() {
                        Some(LocalValue::Class { object, .. }) => Ok(*object),
                        _ => Err(InterpreterError::new("strong handle has no class payload")),
                    })
                    .transpose()?;
                if drop_receiver {
                    if let Some(control) = control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Shared(control));
                    }
                }
                self.push_nullable_class(class, object)?;
            }
            EvaluationTask::BuildWritableSharedReference(payload) => {
                let value = self.pop_local_value()?;
                if !local_value_matches_type(self.program, writable_payload_type(payload), &value) {
                    return Err(InterpreterError::new(
                        "writable shared construction produced another payload type",
                    ));
                }
                let control = Rc::new(RefCell::new(WritableSharedControlValue {
                    strong: 1,
                    weak: 0,
                    payload: Some(value),
                    readonly_accesses: 0,
                    writable_access_active: false,
                }));
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableSharedReference { control, payload });
            }
            EvaluationTask::BuildNullableWritableSharedSome(payload) => {
                let (control, actual) = self.pop_writable_shared_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nullable writable shared construction changed payload type",
                    ));
                }
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableSharedReference {
                        control: Some(control),
                        payload,
                    },
                );
            }
            EvaluationTask::BuildNullableWritableWeakSome(payload) => {
                let (control, actual) = self.pop_writable_weak_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nullable writable weak construction changed payload type",
                    ));
                }
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableWeakReference {
                        control: Some(control),
                        payload,
                    },
                );
            }
            EvaluationTask::FinishWritableSharedShare(payload, drop_receiver) => {
                let (control, actual) = self.pop_writable_shared_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new("writable share changed payload type"));
                }
                {
                    let mut state = control.borrow_mut();
                    state.strong = state.strong.checked_add(1).ok_or_else(|| {
                        InterpreterError::new("writable shared-reference count overflow")
                    })?;
                }
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableShared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableSharedReference { control, payload });
            }
            EvaluationTask::FinishWritableWeakCreation(payload, drop_receiver) => {
                let (control, actual) = self.pop_writable_shared_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "writable weak creation changed payload type",
                    ));
                }
                {
                    let mut state = control.borrow_mut();
                    state.weak = state.weak.checked_add(1).ok_or_else(|| {
                        InterpreterError::new("writable weak-reference count overflow")
                    })?;
                }
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableShared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableWeakReference { control, payload });
            }
            EvaluationTask::FinishWritableWeakAcquire(payload, drop_receiver) => {
                let (control, actual) = self.pop_writable_weak_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "writable weak acquisition changed payload type",
                    ));
                }
                let acquired = {
                    let mut state = control.borrow_mut();
                    if state.strong == 0 {
                        false
                    } else {
                        state.strong = state.strong.checked_add(1).ok_or_else(|| {
                            InterpreterError::new("writable shared-reference count overflow")
                        })?;
                        true
                    }
                };
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableWeak(control.clone()));
                }
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableSharedReference {
                        control: acquired.then_some(control),
                        payload,
                    },
                );
            }
            EvaluationTask::FinishWritableNullSafeShare(payload, drop_receiver) => {
                let (control, actual) = self.pop_nullable_writable_shared_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "null-safe writable share changed payload type",
                    ));
                }
                if let Some(control) = &control {
                    let mut state = control.borrow_mut();
                    state.strong = state.strong.checked_add(1).ok_or_else(|| {
                        InterpreterError::new("writable shared-reference count overflow")
                    })?;
                }
                if drop_receiver {
                    if let Some(control) = &control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableShared(control.clone()));
                    }
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableSharedReference { control, payload });
            }
            EvaluationTask::FinishWritableNullSafeWeakCreation(payload, drop_receiver) => {
                let (control, actual) = self.pop_nullable_writable_shared_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "null-safe writable weak creation changed payload type",
                    ));
                }
                if let Some(control) = &control {
                    let mut state = control.borrow_mut();
                    state.weak = state.weak.checked_add(1).ok_or_else(|| {
                        InterpreterError::new("writable weak-reference count overflow")
                    })?;
                }
                if drop_receiver {
                    if let Some(control) = &control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableShared(control.clone()));
                    }
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableWeakReference { control, payload });
            }
            EvaluationTask::FinishWritableNullSafeWeakAcquire(payload, drop_receiver) => {
                let (control, actual) = self.pop_nullable_writable_weak_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "null-safe writable weak acquisition changed payload type",
                    ));
                }
                let acquired = if let Some(control) = &control {
                    let mut state = control.borrow_mut();
                    if state.strong == 0 {
                        None
                    } else {
                        state.strong = state.strong.checked_add(1).ok_or_else(|| {
                            InterpreterError::new("writable shared-reference count overflow")
                        })?;
                        Some(control.clone())
                    }
                } else {
                    None
                };
                if drop_receiver {
                    if let Some(control) = &control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableWeak(control.clone()));
                    }
                }
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableSharedReference {
                        control: acquired,
                        payload,
                    },
                );
            }
            EvaluationTask::FinishSharedAccessAcquire {
                payload,
                writable,
                drop_receiver,
                span,
            } => {
                let (control, actual) = self.pop_writable_shared_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "shared access acquisition changed payload type",
                    ));
                }
                if let Some(conflict) = register_shared_access(&control, writable)? {
                    return self.shared_access_conflict_panic_step_at(conflict, span);
                }
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableShared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReferenceAccess {
                        control,
                        payload,
                        writable,
                    });
            }
            EvaluationTask::FinishNullableSharedAccessAcquire {
                payload,
                writable,
                drop_receiver,
                span,
            } => {
                let (control, actual) = self.pop_nullable_writable_shared_reference()?;
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nullable shared access acquisition changed payload type",
                    ));
                }
                let Some(control) = control else {
                    self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableSharedReferenceAccess {
                            control: None,
                            payload,
                            writable,
                        },
                    );
                    return Ok(StepOutcome::Continue);
                };
                if let Some(conflict) = register_shared_access(&control, writable)? {
                    return self.shared_access_conflict_panic_step_at(conflict, span);
                }
                if drop_receiver {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableShared(control.clone()));
                }
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableSharedReferenceAccess {
                        control: Some(control),
                        payload,
                        writable,
                    },
                );
            }
            EvaluationTask::Collection(expression) => {
                self.expand_collection_expression(expression)?
            }
            EvaluationTask::NullableCollection(expression) => {
                self.expand_nullable_collection_expression(expression)?
            }
            EvaluationTask::PayloadEnum(expression) => {
                self.expand_payload_enum_expression(expression)?
            }
            EvaluationTask::NullablePayloadEnum(expression) => {
                self.expand_nullable_payload_enum_expression(expression)?
            }
            EvaluationTask::BuildPayloadEnum {
                ty,
                case,
                field_count,
            } => {
                let fields = self.take_call_arguments(field_count)?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::PayloadEnum(PayloadEnumValue {
                        ty,
                        case,
                        moved_fields: vec![false; fields.len()],
                        fields,
                    }));
            }
            EvaluationTask::BuildNullablePayloadEnumSome(ty) => {
                let value = self.pop_payload_enum()?;
                if value.ty != ty {
                    return Err(InterpreterError::new(
                        "MIR nullable payload enum wrapper has another enum type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullablePayloadEnum {
                        ty,
                        value: Some(value),
                    });
            }
            EvaluationTask::AfterPayloadEnumCoalesce { right, .. } => {
                let (ty, value) = self.pop_nullable_payload_enum()?;
                if let Some(value) = value {
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::PayloadEnum(value));
                } else {
                    if right.ty() != ty {
                        return Err(InterpreterError::new(
                            "MIR payload enum coalesce changes enum type",
                        ));
                    }
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::PayloadEnum(right));
                }
            }
            EvaluationTask::AfterNullablePayloadEnumCoalesce { right, .. } => {
                let (ty, value) = self.pop_nullable_payload_enum()?;
                if value.is_some() {
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullablePayloadEnum { ty, value });
                } else {
                    if right.ty() != ty {
                        return Err(InterpreterError::new(
                            "MIR nullable payload enum coalesce changes enum type",
                        ));
                    }
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::NullablePayloadEnum(right));
                }
            }
            EvaluationTask::BuildNullableCollectionSome(collection) => {
                let value = self.pop_collection_value()?.assume_non_null()?;
                if value.ty != collection {
                    return Err(InterpreterError::new(
                        "MIR nullable collection wrapper has another collection type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::nullable(
                        collection,
                        Some(value),
                    )));
            }
            EvaluationTask::FinishNullableCollectionCoalesce { right, transfer } => {
                let value = self.pop_collection_value()?;
                if value.present {
                    let value = if transfer {
                        value
                    } else {
                        CollectionValue::nullable(value.ty, Some(value.assume_non_null()?))
                    };
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::Collection(value));
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::NullableCollection(right));
                }
            }
            EvaluationTask::BuildCollection { collection, keyed } => {
                let definition = self
                    .program
                    .collection_types
                    .get(collection.0)
                    .ok_or_else(|| InterpreterError::new("collection type does not exist"))?;
                let key_type = definition.key;
                let value_type = definition.value;
                let value_count = keyed.len() + keyed.iter().filter(|keyed| **keyed).count();
                let values = self.take_call_arguments(value_count)?;
                let mut values = values.into_iter();
                let mut entries: Vec<(Option<LocalValue>, LocalValue)> =
                    Vec::with_capacity(keyed.len());
                let kind = self.program.collection_types[collection.0].kind;
                let unique = matches!(
                    kind,
                    mir::CollectionKind::Set | mir::CollectionKind::SortedSet
                );
                let mut drops = Vec::new();
                for keyed in keyed {
                    let key = keyed.then(|| values.next()).flatten();
                    let value = values.next().ok_or_else(|| {
                        InterpreterError::new("MIR collection literal produced too few values")
                    })?;
                    if unique
                        && entries.iter().any(|(_, current)| {
                            collection_values_equal(value_type, current, &value)
                        })
                    {
                        if let Some(key) = key {
                            collect_owned_objects_from_value(key, &mut drops);
                        }
                        collect_owned_objects_from_value(value, &mut drops);
                    } else if let Some(position) = key.as_ref().and_then(|key| {
                        entries.iter().position(|(current, _)| {
                            current.as_ref().is_some_and(|current| {
                                key_type.is_some_and(|ty| collection_values_equal(ty, current, key))
                            })
                        })
                    }) {
                        let (old_key, old_value) =
                            std::mem::replace(&mut entries[position], (key, value));
                        if let Some(old_key) = old_key {
                            collect_owned_objects_from_value(old_key, &mut drops);
                        }
                        collect_owned_objects_from_value(old_value, &mut drops);
                    } else {
                        entries.push((key, value));
                    }
                }
                for drop in drops {
                    self.push_owned_drop_task(drop)?;
                }
                order_collection_entries(definition, &mut entries)?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::new(
                        collection, entries,
                    )));
            }
            EvaluationTask::BuildCollectionFill {
                collection,
                count_span,
                initialize,
            } => {
                let count = self.pop_local_value()?;
                let LocalValue::Scalar(mir::ScalarValue::Integer(count)) = count else {
                    return Err(InterpreterError::new(
                        "MIR collection fill count produced another value type",
                    ));
                };
                if count.ty != IntegerType::Int64 {
                    return Err(InterpreterError::new(
                        "MIR collection fill count is not canonical int",
                    ));
                }
                let count = count.signed_value();
                if count < 0 {
                    return self.runtime_panic_step_with_facts_at(
                        "P1311",
                        count_span,
                        vec![RuntimeFact {
                            name: doria_diagnostic_catalogue::COLLECTION_FILL_COUNT_FACT
                                .to_string(),
                            value: RuntimeFactValue::Signed(count as i64),
                        }],
                    );
                }
                let count = usize::try_from(count).map_err(|_| {
                    InterpreterError::new("MIR collection fill count exceeds host capacity")
                })?;
                if initialize {
                    let mut entries = Vec::new();
                    if entries.try_reserve_exact(count).is_err() {
                        return self.runtime_panic_step_at("P1313", count_span);
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::Collection(CollectionValue::new(
                            collection, entries,
                        )));
                    return Ok(StepOutcome::Continue);
                }
                let value = self.pop_local_value()?;
                if !matches!(
                    value,
                    LocalValue::Scalar(_)
                        | LocalValue::NullableScalar { .. }
                        | LocalValue::String(_)
                        | LocalValue::PayloadEnum(_)
                        | LocalValue::NullablePayloadEnum { .. }
                        | LocalValue::ForeignAggregate(_)
                        | LocalValue::NullableForeignAggregate { .. }
                ) {
                    return Err(InterpreterError::new(
                        "MIR collection fill value is not a supported Copy value",
                    ));
                }
                let entries = match repeat_collection_entries(value.clone(), count) {
                    Ok(entries) => entries,
                    Err(code) => return self.runtime_panic_step_at(code, count_span),
                };
                inline_value::retain_collection_claims(&mut self.cancellation_states, &entries)?;
                let mut drops = Vec::new();
                collect_owned_objects_from_value(value, &mut drops);
                for drop in drops {
                    self.push_owned_drop_task(drop)?;
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::new(
                        collection, entries,
                    )));
            }
            EvaluationTask::LoadCollectionValue {
                collection,
                index_span,
                transfer,
                positional,
            } => {
                let index = self.pop_local_value()?;
                let mut value = match self
                    .collection_value_at(collection, &index, transfer, positional)
                {
                    Ok(value) => value,
                    Err(error) => return self.collection_access_panic_step_at(error, index_span),
                };
                if !transfer {
                    match &mut value {
                        LocalValue::Function(function) => function.owns_environment = false,
                        LocalValue::NullableFunction {
                            value: Some(function),
                            ..
                        } => {
                            function.owns_environment = false;
                        }
                        _ => {}
                    }
                }
                self.push_local_value(value)?;
            }
            EvaluationTask::CollectionAdd {
                collection,
                op,
                has_index,
            } => {
                let value = self.pop_local_value()?;
                if op == mir::CollectionMutationOp::Initialize {
                    let key = has_index.then(|| self.pop_local_value()).transpose()?;
                    self.collection_local(collection)?
                        .entries_mut()
                        .push((key, value));
                    return Ok(StepOutcome::Continue);
                }
                let index = has_index
                    .then(|| self.pop_integer().map(|value| value.signed_value()))
                    .transpose()?;
                let collection_kind = {
                    let collection = self.collection_local(collection)?;
                    self.program.collection_types[collection.ty.0].kind
                };
                match op {
                    mir::CollectionMutationOp::Add | mir::CollectionMutationOp::Initialize => {
                        let collection = self.collection_local(collection)?;
                        if collection
                            .entries()
                            .iter()
                            .any(|(_, current)| current == &value)
                            && matches!(
                                collection_kind,
                                mir::CollectionKind::Set | mir::CollectionKind::SortedSet
                            )
                        {
                            self.queue_value_drops(value)?;
                            return Ok(StepOutcome::Continue);
                        }
                        collection.entries_mut().push((None, value));
                        if collection_kind == mir::CollectionKind::SortedSet {
                            let definition = &self.program.collection_types[collection.ty.0];
                            order_collection_entries(definition, &mut collection.entries_mut())?;
                        }
                    }
                    mir::CollectionMutationOp::InsertAt => {
                        let index = index.expect("insertAt task carries an index");
                        let collection = self.collection_local(collection)?;
                        let length = collection.entries().len();
                        if index < 0 || index as u128 > length as u128 {
                            return self.collection_access_panic_step(
                                CollectionAccessError::Bounds {
                                    code: "P1310",
                                    index: index as i64,
                                    length,
                                },
                            );
                        }
                        collection
                            .entries_mut()
                            .insert(index as usize, (None, value));
                    }
                    mir::CollectionMutationOp::Remove => {
                        let position = self
                            .collection_local(collection)?
                            .entries()
                            .iter()
                            .position(|(_, current)| current == &value);
                        if let Some(position) = position {
                            let (_, removed) = self
                                .collection_local(collection)?
                                .entries_mut()
                                .remove(position);
                            self.queue_value_drops(removed)?;
                        }
                        self.queue_value_drops(value)?;
                    }
                    mir::CollectionMutationOp::Push => {
                        let collection = self.collection_local(collection)?;
                        collection.entries_mut().push((None, value));
                        let definition = &self.program.collection_types[collection.ty.0];
                        order_collection_entries(definition, &mut collection.entries_mut())?;
                    }
                    mir::CollectionMutationOp::PushFront => {
                        self.collection_local(collection)?
                            .entries_mut()
                            .insert(0, (None, value));
                    }
                    mir::CollectionMutationOp::PushBack => {
                        self.collection_local(collection)?
                            .entries_mut()
                            .push((None, value));
                    }
                }
            }
            EvaluationTask::CollectionSet(collection) => {
                let value = self.pop_local_value()?;
                let key = self.pop_local_value()?;
                let position = self
                    .collection_local(collection)?
                    .entries()
                    .iter()
                    .position(|(current, _)| current.as_ref() == Some(&key));
                if let Some(position) = position {
                    let current = self.collection_local(collection)?;
                    let old = std::mem::replace(&mut current.entries_mut()[position].1, value);
                    self.queue_value_drops(old)?;
                    self.queue_value_drops(key)?;
                } else {
                    self.collection_local(collection)?
                        .entries_mut()
                        .push((Some(key), value));
                }
                let collection = self.collection_local(collection)?;
                if self.program.collection_types[collection.ty.0].kind
                    == mir::CollectionKind::SortedDictionary
                {
                    let definition = &self.program.collection_types[collection.ty.0];
                    order_collection_entries(definition, &mut collection.entries_mut())?;
                }
            }
            EvaluationTask::AssignCollectionIndex(collection, positional) => {
                let value = self.pop_local_value()?;
                let index = self.pop_local_value()?;
                if let Some(region) = self.element_region(collection)? {
                    let position = match self.collection_position(collection, &index, positional) {
                        Ok(position) => position,
                        Err(error) => return self.collection_access_panic_step(error),
                    };
                    if let Some(old) = self.replace_region_element(region, position, value)? {
                        self.queue_value_drops(old)?;
                    }
                    return Ok(StepOutcome::Continue);
                }
                let keyed = {
                    let collection = self.collection_local(collection)?;
                    self.program.collection_types[collection.ty.0].key.is_some()
                };
                match self.collection_position(collection, &index, positional) {
                    Ok(position) => {
                        let current = self.collection_local(collection)?;
                        let old = std::mem::replace(&mut current.entries_mut()[position].1, value);
                        self.queue_value_drops(old)?;
                    }
                    Err(_) if keyed => {
                        self.collection_local(collection)?
                            .entries_mut()
                            .push((Some(index), value));
                    }
                    Err(error) => return self.collection_access_panic_step(error),
                }
                let collection = self.collection_local(collection)?;
                if self.program.collection_types[collection.ty.0].kind
                    == mir::CollectionKind::SortedDictionary
                {
                    let definition = &self.program.collection_types[collection.ty.0];
                    order_collection_entries(definition, &mut collection.entries_mut())?;
                }
            }
            EvaluationTask::CollectionHas {
                collection,
                op,
                ownership,
            } => {
                let needle = self.pop_local_value()?;
                let (found, needle_type) = {
                    let collection = self.collection_local(collection)?;
                    let definition = &self.program.collection_types[collection.ty.0];
                    let needle_type = if op == mir::CollectionMembershipOp::Contains {
                        definition.key.unwrap_or(definition.value)
                    } else {
                        definition.value
                    };
                    if op == mir::CollectionMembershipOp::Contains && definition.key.is_some() {
                        (
                            collection.entries().iter().any(|(key, _)| {
                                key.as_ref().is_some_and(|key| {
                                    collection_values_equal(needle_type, key, &needle)
                                })
                            }),
                            needle_type,
                        )
                    } else {
                        (
                            collection.entries().iter().any(|(_, value)| {
                                collection_values_equal(needle_type, value, &needle)
                            }),
                            needle_type,
                        )
                    }
                };
                if op == mir::CollectionMembershipOp::Add {
                    if found {
                        if ownership == mir::MixedOwnership::Owned {
                            self.queue_value_drops(needle)?;
                        }
                    } else {
                        let collection = self.collection_local(collection)?;
                        collection.entries_mut().push((None, needle));
                        if self.program.collection_types[collection.ty.0].kind
                            == mir::CollectionKind::SortedSet
                        {
                            let definition = &self.program.collection_types[collection.ty.0];
                            order_collection_entries(definition, &mut collection.entries_mut())?;
                        }
                    }
                    self.push_scalar(mir::ScalarValue::Bool(!found))?;
                    return Ok(StepOutcome::Continue);
                }
                let result = match op {
                    mir::CollectionMembershipOp::Contains
                    | mir::CollectionMembershipOp::ContainsValue => found,
                    mir::CollectionMembershipOp::Remove => {
                        let position = {
                            let collection = self.collection_local(collection)?;
                            let position = collection.entries().iter().position(|(_, value)| {
                                collection_values_equal(needle_type, value, &needle)
                            });
                            position
                        };
                        if let Some(position) = position {
                            let (_, removed) = self
                                .collection_local(collection)?
                                .entries_mut()
                                .remove(position);
                            self.queue_value_drops(removed)?;
                            true
                        } else {
                            false
                        }
                    }
                    mir::CollectionMembershipOp::Add => unreachable!("handled above"),
                };
                if ownership == mir::MixedOwnership::Owned {
                    self.queue_value_drops(needle)?;
                }
                self.push_scalar(mir::ScalarValue::Bool(result))?;
            }
            EvaluationTask::CollectionIndexOf {
                collection,
                ownership,
            } => {
                let needle = self.pop_local_value()?;
                let position = {
                    let collection = self.collection_local(collection)?;
                    let definition = &self.program.collection_types[collection.ty.0];
                    let position = collection.entries().iter().position(|(_, value)| {
                        collection_values_equal(definition.value, value, &needle)
                    });
                    position
                };
                if ownership == mir::MixedOwnership::Owned {
                    self.queue_value_drops(needle)?;
                }
                let value = position.map(|position| {
                    mir::ScalarValue::Integer(
                        crate::numeric::IntegerValue::from_i128(
                            crate::numeric::IntegerType::Int64,
                            position as i128,
                        )
                        .expect("collection position fits Doria int"),
                    )
                });
                self.push_nullable_scalar(
                    mir::ScalarType::Integer(crate::numeric::IntegerType::Int64),
                    value,
                )?;
            }
            EvaluationTask::CollectionIsEmpty(collection) => {
                let empty = self.collection_local(collection)?.entries().is_empty();
                self.push_scalar(mir::ScalarValue::Bool(empty))?;
            }
            EvaluationTask::CollectionLength(collection) => {
                let length = self.collection_local(collection)?.entries().len();
                self.push_scalar(mir::ScalarValue::Integer(
                    IntegerValue::from_i128(IntegerType::Int64, length as i128)
                        .expect("collection length fits interpreter address space"),
                ))?;
            }
            EvaluationTask::CollectionIndexScalar(collection, positional) => {
                let index = self.pop_local_value()?;
                let value = match self.collection_value_at(collection, &index, false, positional) {
                    Ok(value) => value,
                    Err(error) => return self.collection_access_panic_step(error),
                };
                let LocalValue::Scalar(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR indexed scalar produced another value type",
                    ));
                };
                self.push_scalar(value)?;
            }
            EvaluationTask::CollectionKeyScalar(collection) => {
                let offset = self.pop_collection_offset()?;
                let value = self.collection_key_at(collection, offset)?;
                let LocalValue::Scalar(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR collection key produced another value type",
                    ));
                };
                self.push_scalar(value)?;
            }
            EvaluationTask::CollectionKeyString(collection) => {
                let offset = self.pop_collection_offset()?;
                let value = self.collection_key_at(collection, offset)?;
                let LocalValue::String(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR collection key produced another value type",
                    ));
                };
                self.push_string(value)?;
            }
            EvaluationTask::DictionaryGet {
                collection,
                expected,
                access,
            } => {
                let key = self.pop_local_value()?;
                // Resolve readonly accesses once. The selected slot travels
                // with the value, including through nullable result wrapping.
                let borrowed_access = matches!(
                    access,
                    mir::NullableCollectionAccess::Get
                        | mir::NullableCollectionAccess::Index
                        | mir::NullableCollectionAccess::First
                        | mir::NullableCollectionAccess::Last
                        | mir::NullableCollectionAccess::At
                );
                let position = if borrowed_access {
                    let length = self.element_count(collection)?;
                    match access {
                        mir::NullableCollectionAccess::First => (length != 0).then_some(0),
                        mir::NullableCollectionAccess::Last => length.checked_sub(1),
                        mir::NullableCollectionAccess::At => {
                            let LocalValue::Scalar(mir::ScalarValue::Integer(offset)) = &key else {
                                return Err(InterpreterError::new(
                                    "MIR collection offset is not an integer",
                                ));
                            };
                            // A negative offset is absent, as it is in the
                            // native runtime's optional read.
                            usize::try_from(offset.signed_value())
                                .ok()
                                .filter(|offset| *offset < length)
                        }
                        _ => match self.collection_position(collection, &key, false) {
                            Ok(position) => Some(position),
                            Err(_) if access == mir::NullableCollectionAccess::Get => None,
                            Err(error) => return self.collection_access_panic_step(error),
                        },
                    }
                } else {
                    None
                };
                let place =
                    // An indexed element is a place whatever its type: a
                    // writable argument that reads it lends the element.
                    if let Some(position) = position.filter(|_| {
                        expected.has_move_ownership()
                            || access == mir::NullableCollectionAccess::Index
                    }) {
                        self.place_for_collection_element(collection, position)?
                    } else {
                        None
                    };
                let value = match access {
                    mir::NullableCollectionAccess::Get
                    | mir::NullableCollectionAccess::Index
                    | mir::NullableCollectionAccess::First
                    | mir::NullableCollectionAccess::Last
                    | mir::NullableCollectionAccess::At => match position {
                        Some(position) => Some(self.element_at(collection, position)?),
                        None => None,
                    },
                    mir::NullableCollectionAccess::Remove => {
                        let position = self
                            .collection_local(collection)?
                            .entries()
                            .iter()
                            .position(|(current, _)| current.as_ref() == Some(&key));
                        if let Some(position) = position {
                            let (removed_key, value) = self
                                .collection_local(collection)?
                                .entries_mut()
                                .remove(position);
                            if let Some(removed_key) = removed_key {
                                self.queue_value_drops(removed_key)?;
                            }
                            Some(value)
                        } else {
                            None
                        }
                    }
                    mir::NullableCollectionAccess::Pop => {
                        let collection = self.collection_local(collection)?;
                        if self.program.collection_types[collection.ty.0].kind
                            == mir::CollectionKind::PriorityQueue
                        {
                            let empty = collection.entries().is_empty();
                            (!empty).then(|| collection.entries_mut().remove(0).1)
                        } else {
                            collection.entries_mut().pop().map(|(_, value)| value)
                        }
                    }
                    mir::NullableCollectionAccess::PopFront => {
                        let collection = self.collection_local(collection)?;
                        let empty = collection.entries().is_empty();
                        (!empty).then(|| collection.entries_mut().remove(0).1)
                    }
                    mir::NullableCollectionAccess::PopBack => self
                        .collection_local(collection)?
                        .entries_mut()
                        .pop()
                        .map(|(_, value)| value),
                    mir::NullableCollectionAccess::RemoveAt => {
                        let LocalValue::Scalar(mir::ScalarValue::Integer(offset)) = key else {
                            return Err(InterpreterError::new(
                                "MIR collection offset is not an integer",
                            ));
                        };
                        let index = offset.signed_value() as i64;
                        let values = self.collection_local(collection)?;
                        let length = values.entries().len();
                        let Ok(position) = usize::try_from(index) else {
                            return self.collection_access_panic_step(
                                CollectionAccessError::Bounds {
                                    code: "P1310",
                                    index,
                                    length,
                                },
                            );
                        };
                        if position >= length {
                            return self.collection_access_panic_step(
                                CollectionAccessError::Bounds {
                                    code: "P1310",
                                    index,
                                    length,
                                },
                            );
                        }
                        let removed = values.entries_mut().remove(position).1;
                        Some(removed)
                    }
                };
                match (expected, value) {
                    (mir::Type::Region(kind), Some(LocalValue::ByteRegion(mut value)))
                        if value.kind == kind =>
                    {
                        value.nullable = true;
                        self.current_frame_mut()?
                            .values
                            .push(EvaluationValue::ByteRegion(value));
                    }
                    (mir::Type::Region(kind), None) => {
                        self.current_frame_mut()?
                            .values
                            .push(EvaluationValue::ByteRegion(ByteRegionValue::absent(kind)));
                    }
                    (mir::Type::Mixed, Some(LocalValue::Mixed(value))) => {
                        self.push_nullable_mixed(Some(value))?
                    }
                    (mir::Type::Mixed, Some(LocalValue::NullableMixed(value))) => {
                        self.push_nullable_mixed(value)?
                    }
                    (mir::Type::Mixed, None) => self.push_nullable_mixed(None)?,
                    (mir::Type::Collection(ty), Some(LocalValue::Collection(mut value)))
                        if ty == value.ty =>
                    {
                        value.nullable = true;
                        self.current_frame_mut()?
                            .values
                            .push(EvaluationValue::Collection(value));
                    }
                    (mir::Type::Collection(ty), None) => {
                        self.current_frame_mut()?
                            .values
                            .push(EvaluationValue::Collection(CollectionValue::nullable(
                                ty, None,
                            )));
                    }
                    (mir::Type::Scalar(ty), Some(LocalValue::Scalar(value)))
                        if value.ty() == ty =>
                    {
                        self.push_nullable_scalar(ty, Some(value))?;
                    }
                    (mir::Type::Scalar(ty), None) => {
                        self.push_nullable_scalar(ty, None)?;
                    }
                    (
                        mir::Type::Scalar(ty),
                        Some(LocalValue::NullableScalar { ty: actual, value }),
                    ) if ty == actual => self.push_nullable_scalar(ty, value)?,
                    (mir::Type::String, Some(LocalValue::String(value))) => {
                        self.push_nullable_string(Some(value))?;
                    }
                    (mir::Type::String, None) => {
                        self.push_nullable_string(None)?;
                    }
                    (mir::Type::String, Some(LocalValue::NullableString(value))) => {
                        self.push_nullable_string(value)?;
                    }
                    (
                        mir::Type::Class(class),
                        Some(LocalValue::Class {
                            object,
                            class: actual,
                        }),
                    ) if class == actual => {
                        self.push_nullable_class(class, Some(object))?;
                    }
                    (mir::Type::Class(class), None) => {
                        self.push_nullable_class(class, None)?;
                    }
                    (
                        mir::Type::Class(class),
                        Some(LocalValue::NullableClass {
                            object,
                            class: actual,
                        }),
                    ) if class == actual => self.push_nullable_class(class, object)?,
                    (
                        mir::Type::SharedReference(class),
                        Some(LocalValue::SharedReference {
                            control,
                            class: actual,
                        }),
                    ) if class == actual => self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableSharedReference {
                            control: Some(control),
                            class,
                        },
                    ),
                    (mir::Type::SharedReference(class), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableSharedReference {
                            control: None,
                            class,
                        }),
                    (
                        mir::Type::NullableSharedReference(class),
                        Some(LocalValue::NullableSharedReference {
                            control,
                            class: actual,
                        }),
                    ) if class == actual => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableSharedReference { control, class }),
                    (mir::Type::NullableSharedReference(class), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableSharedReference {
                            control: None,
                            class,
                        }),
                    (
                        mir::Type::WeakReference(class),
                        Some(LocalValue::WeakReference {
                            control,
                            class: actual,
                        }),
                    ) if class == actual => self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableWeakReference {
                            control: Some(control),
                            class,
                        },
                    ),
                    (mir::Type::WeakReference(class), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWeakReference {
                            control: None,
                            class,
                        }),
                    (
                        mir::Type::NullableWeakReference(class),
                        Some(LocalValue::NullableWeakReference {
                            control,
                            class: actual,
                        }),
                    ) if class == actual => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWeakReference { control, class }),
                    (mir::Type::NullableWeakReference(class), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWeakReference {
                            control: None,
                            class,
                        }),
                    (
                        mir::Type::WritableSharedReference(payload),
                        Some(LocalValue::WritableSharedReference {
                            control,
                            payload: actual,
                        }),
                    ) if payload == actual => self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableWritableSharedReference {
                            control: Some(control),
                            payload,
                        },
                    ),
                    (mir::Type::WritableSharedReference(payload), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWritableSharedReference {
                            control: None,
                            payload,
                        }),
                    (
                        mir::Type::NullableWritableSharedReference(payload),
                        Some(LocalValue::NullableWritableSharedReference {
                            control,
                            payload: actual,
                        }),
                    ) if payload == actual => self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableWritableSharedReference { control, payload },
                    ),
                    (mir::Type::NullableWritableSharedReference(payload), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWritableSharedReference {
                            control: None,
                            payload,
                        }),
                    (
                        mir::Type::WritableWeakReference(payload),
                        Some(LocalValue::WritableWeakReference {
                            control,
                            payload: actual,
                        }),
                    ) if payload == actual => self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableWritableWeakReference {
                            control: Some(control),
                            payload,
                        },
                    ),
                    (mir::Type::WritableWeakReference(payload), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWritableWeakReference {
                            control: None,
                            payload,
                        }),
                    (
                        mir::Type::NullableWritableWeakReference(payload),
                        Some(LocalValue::NullableWritableWeakReference {
                            control,
                            payload: actual,
                        }),
                    ) if payload == actual => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWritableWeakReference { control, payload }),
                    (mir::Type::NullableWritableWeakReference(payload), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWritableWeakReference {
                            control: None,
                            payload,
                        }),
                    (mir::Type::PayloadEnum(ty), Some(LocalValue::PayloadEnum(value)))
                        if ty == value.ty =>
                    {
                        self.current_frame_mut()?.values.push(
                            EvaluationValue::NullablePayloadEnum {
                                ty,
                                value: Some(value),
                            },
                        )
                    }
                    (mir::Type::PayloadEnum(ty), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullablePayloadEnum { ty, value: None }),
                    (
                        mir::Type::ForeignAggregate(ty),
                        Some(LocalValue::ForeignAggregate(value)),
                    ) if ty == value.ty => self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableForeignAggregate {
                            ty,
                            value: Some(value),
                        },
                    ),
                    (mir::Type::ForeignAggregate(ty), None) => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableForeignAggregate { ty, value: None }),
                    (
                        mir::Type::ForeignAggregate(ty),
                        Some(LocalValue::NullableForeignAggregate { ty: actual, value }),
                    ) if ty == actual => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableForeignAggregate { ty, value }),
                    (
                        mir::Type::PayloadEnum(ty),
                        Some(LocalValue::NullablePayloadEnum { ty: actual, value }),
                    ) if ty == actual => self
                        .current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullablePayloadEnum { ty, value }),
                    (mir::Type::Interface(interface), Some(LocalValue::Error(value))) => {
                        self.push_nullable_error(interface, Some(value))?;
                    }
                    (mir::Type::Interface(interface), None) => {
                        self.push_nullable_error(interface, None)?
                    }
                    (
                        mir::Type::Interface(_),
                        Some(LocalValue::NullableError { interface, value }),
                    ) => {
                        self.push_nullable_error(interface, value)?;
                    }
                    (
                        mir::Type::Function(function_type),
                        Some(LocalValue::Function(mut function)),
                    ) if function.function_type == function_type => {
                        let transferred = matches!(
                            access,
                            mir::NullableCollectionAccess::Remove
                                | mir::NullableCollectionAccess::Pop
                                | mir::NullableCollectionAccess::PopFront
                                | mir::NullableCollectionAccess::PopBack
                        );
                        if !transferred {
                            function.owns_environment = false;
                        }
                        self.push_local_value(LocalValue::NullableFunction {
                            function_type,
                            value: Some(function),
                        })?;
                    }
                    (mir::Type::Function(function_type), None) => {
                        self.push_local_value(LocalValue::NullableFunction {
                            function_type,
                            value: None,
                        })?;
                    }
                    (
                        mir::Type::Function(function_type),
                        Some(LocalValue::NullableFunction {
                            function_type: actual,
                            mut value,
                        }),
                    ) if actual == function_type => {
                        if !matches!(
                            access,
                            mir::NullableCollectionAccess::Remove
                                | mir::NullableCollectionAccess::Pop
                                | mir::NullableCollectionAccess::PopFront
                                | mir::NullableCollectionAccess::PopBack
                        ) {
                            if let Some(function) = &mut value {
                                function.owns_environment = false;
                            }
                        }
                        self.push_local_value(LocalValue::NullableFunction {
                            function_type,
                            value,
                        })?;
                    }
                    (expected, value) if expected.shared_access().is_some() => {
                        let access = expected
                            .shared_access()
                            .expect("guarded shared access collection result");
                        let control = match (access.nullable, value) {
                            (
                                false,
                                Some(LocalValue::SharedReferenceAccess {
                                    control,
                                    payload,
                                    writable,
                                }),
                            ) if payload == access.payload && writable == access.writable => {
                                Some(control)
                            }
                            (
                                true,
                                Some(LocalValue::NullableSharedReferenceAccess {
                                    control,
                                    payload,
                                    writable,
                                }),
                            ) if payload == access.payload && writable == access.writable => {
                                control
                            }
                            (_, None) => None,
                            _ => {
                                return Err(InterpreterError::new(
                                    "Dictionary::get produced another shared access type",
                                ));
                            }
                        };
                        self.current_frame_mut()?.values.push(
                            EvaluationValue::NullableSharedReferenceAccess {
                                control,
                                payload: access.payload,
                                writable: access.writable,
                            },
                        );
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "Dictionary::get produced another value type",
                        ));
                    }
                }
                if borrowed_access {
                    self.current_frame_mut()?.values.set_place(place);
                }
            }
            EvaluationTask::CollectionIndexClass {
                collection,
                class,
                transfer,
                positional,
            } => {
                let index = self.pop_local_value()?;
                let value = match self.collection_value_at(collection, &index, transfer, positional)
                {
                    Ok(value) => value,
                    Err(error) => return self.collection_access_panic_step(error),
                };
                let LocalValue::Class {
                    object,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "MIR indexed class produced another value type",
                    ));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "MIR indexed class has another class type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class {
                        object,
                        class: actual,
                    });
            }
            EvaluationTask::CollectionIndexShared {
                collection,
                class,
                weak,
                nullable,
                transfer,
                positional,
            } => {
                let index = self.pop_local_value()?;
                let value = match self.collection_value_at(collection, &index, transfer, positional)
                {
                    Ok(value) => value,
                    Err(error) => return self.collection_access_panic_step(error),
                };
                let value = match (weak, nullable, value) {
                    (
                        false,
                        false,
                        LocalValue::SharedReference {
                            control,
                            class: actual,
                        },
                    ) if actual == class => EvaluationValue::SharedReference { control, class },
                    (
                        true,
                        false,
                        LocalValue::WeakReference {
                            control,
                            class: actual,
                        },
                    ) if actual == class => EvaluationValue::WeakReference { control, class },
                    (
                        false,
                        true,
                        LocalValue::NullableSharedReference {
                            control,
                            class: actual,
                        },
                    ) if actual == class => {
                        EvaluationValue::NullableSharedReference { control, class }
                    }
                    (
                        true,
                        true,
                        LocalValue::NullableWeakReference {
                            control,
                            class: actual,
                        },
                    ) if actual == class => {
                        EvaluationValue::NullableWeakReference { control, class }
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR indexed shared handle has another type",
                        ));
                    }
                };
                self.current_frame_mut()?.values.push(value);
            }
            EvaluationTask::CollectionIndexWritableShared {
                collection,
                payload,
                weak,
                nullable,
                transfer,
                positional,
            } => {
                let index = self.pop_local_value()?;
                let value = match self.collection_value_at(collection, &index, transfer, positional)
                {
                    Ok(value) => value,
                    Err(error) => return self.collection_access_panic_step(error),
                };
                let value = match (weak, nullable, value) {
                    (
                        false,
                        false,
                        LocalValue::WritableSharedReference {
                            control,
                            payload: actual,
                        },
                    ) if actual == payload => {
                        EvaluationValue::WritableSharedReference { control, payload }
                    }
                    (
                        true,
                        false,
                        LocalValue::WritableWeakReference {
                            control,
                            payload: actual,
                        },
                    ) if actual == payload => {
                        EvaluationValue::WritableWeakReference { control, payload }
                    }
                    (
                        false,
                        true,
                        LocalValue::NullableWritableSharedReference {
                            control,
                            payload: actual,
                        },
                    ) if actual == payload => {
                        EvaluationValue::NullableWritableSharedReference { control, payload }
                    }
                    (
                        true,
                        true,
                        LocalValue::NullableWritableWeakReference {
                            control,
                            payload: actual,
                        },
                    ) if actual == payload => {
                        EvaluationValue::NullableWritableWeakReference { control, payload }
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR indexed writable shared handle has another type",
                        ));
                    }
                };
                self.current_frame_mut()?.values.push(value);
            }
            EvaluationTask::CollectionIndexSharedAccess {
                collection,
                payload,
                writable,
                nullable,
                remove,
                positional,
            } => {
                let index = self.pop_local_value()?;
                let value = match self.collection_value_at(collection, &index, remove, positional) {
                    Ok(value) => value,
                    Err(error) => return self.collection_access_panic_step(error),
                };
                let result = match (nullable, value) {
                    (
                        false,
                        LocalValue::SharedReferenceAccess {
                            control,
                            payload: actual,
                            writable: actual_writable,
                        },
                    ) if actual == payload && actual_writable == writable => {
                        EvaluationValue::SharedReferenceAccess {
                            control,
                            payload,
                            writable,
                        }
                    }
                    (
                        true,
                        LocalValue::NullableSharedReferenceAccess {
                            control,
                            payload: actual,
                            writable: actual_writable,
                        },
                    ) if actual == payload && actual_writable == writable => {
                        EvaluationValue::NullableSharedReferenceAccess {
                            control,
                            payload,
                            writable,
                        }
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR indexed shared access produced another value type",
                        ));
                    }
                };
                self.current_frame_mut()?.values.push(result);
            }
            EvaluationTask::BuildClassNew {
                class,
                properties,
                constructor,
                argument_count,
                argument_places,
                property_expression_count,
                temporary_arg_drops,
                checked,
                call_site,
            } => {
                let argument_places =
                    self.evaluated_argument_places(argument_count, argument_places)?;
                let arguments = self.take_call_arguments(argument_count)?;
                let property_expressions = self.take_call_arguments(property_expression_count)?;
                self.set_active_panic_site(call_site)?;
                let object_id = self.next_object;
                self.next_object += 1;
                let class_definition = self.program.classes.get(class.0).ok_or_else(|| {
                    InterpreterError::new(format!("MIR class#{} does not exist", class.0))
                })?;
                if class_definition.runtime_payload
                    == Some(mir::RuntimeClassPayload::CancellationSource)
                    && self
                        .cancellation_states
                        .insert(object_id as u128, inline_value::CancellationState::new(1))
                        .is_some()
                {
                    return Err(InterpreterError::new(
                        "cancellation source identity is already live",
                    ));
                }
                let mut slots = vec![None; class_definition.properties.len()];
                let mut expression_values = property_expressions.into_iter();
                for property in &properties {
                    let value = match &property.source {
                        mir::PropertyValueSource::Expression(_) => {
                            expression_values.next().ok_or_else(|| {
                                InterpreterError::new(
                                    "MIR class construction produced too few property values",
                                )
                            })?
                        }
                        mir::PropertyValueSource::ConstructorArgument(index) => {
                            arguments.get(*index).cloned().ok_or_else(|| {
                                InterpreterError::new(format!(
                                    "MIR constructor argument {index} does not exist"
                                ))
                            })?
                        }
                        mir::PropertyValueSource::ConstructorBody => continue,
                    };
                    let slot = slots.get_mut(property.property.index).ok_or_else(|| {
                        InterpreterError::new(format!(
                            "MIR property{} does not exist",
                            property.property.index
                        ))
                    })?;
                    *slot = Some(value);
                }
                self.heap.insert(object_id, ObjectValue::new(class, slots));
                if let Some(constructor) = constructor {
                    let mut temporary_drops = Vec::new();
                    for index in temporary_arg_drops {
                        collect_owned_objects_from_value(
                            arguments[index].clone(),
                            &mut temporary_drops,
                        );
                    }
                    let mut constructor_arguments = Vec::with_capacity(arguments.len() + 1);
                    constructor_arguments.push(LocalValue::Class {
                        object: object_id,
                        class,
                    });
                    constructor_arguments.extend(arguments);
                    let mut constructor_argument_places =
                        Vec::with_capacity(argument_places.len() + 1);
                    constructor_argument_places.push(None);
                    constructor_argument_places.extend(argument_places);
                    if !temporary_drops.is_empty() {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .extend(temporary_drops);
                    }
                    if let Some(checked) = checked {
                        self.push_checked_frame(
                            constructor,
                            &constructor_arguments,
                            &constructor_argument_places,
                            CheckedContinuation::Construct {
                                result: checked.result,
                                error: checked.error,
                                success: checked.success,
                                failure: checked.failure,
                                object: object_id,
                                class,
                            },
                            checked.call_site,
                        )?;
                    } else {
                        self.current_frame_mut()?
                            .tasks
                            .push(EvaluationTask::FinishClassNew {
                                object: object_id,
                                class,
                            });
                        self.push_frame(
                            constructor,
                            &constructor_arguments,
                            &constructor_argument_places,
                            Some(ReturnExpectation::Void),
                            Some(call_site),
                        )?;
                    }
                } else {
                    if checked.is_some() {
                        return Err(InterpreterError::new(
                            "checked construction has no constructor",
                        ));
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::Class {
                            object: object_id,
                            class,
                        });
                }
            }
            EvaluationTask::FinishClassNew { object, class } => {
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class { object, class });
            }
            EvaluationTask::BuildNullableSome => {
                let value = self.pop_string()?;
                self.push_nullable_string(Some(value))?;
            }
            EvaluationTask::BuildNullableScalarSome(ty) => {
                let value = self.pop_scalar()?;
                if value.ty() != ty {
                    return Err(InterpreterError::new(
                        "nullable scalar payload type mismatch",
                    ));
                }
                self.push_nullable_scalar(ty, Some(value))?;
            }
            EvaluationTask::ParseNullableScalar(ty) => {
                let text = self.pop_string()?;
                let trimmed = text.trim();
                let value = match ty {
                    mir::ScalarType::Integer(IntegerType::Int64) => trimmed
                        .parse::<i64>()
                        .ok()
                        .and_then(|value| {
                            IntegerValue::from_i128(IntegerType::Int64, i128::from(value))
                        })
                        .map(mir::ScalarValue::Integer),
                    mir::ScalarType::Float(FloatType::Float64) => trimmed
                        .parse::<f64>()
                        .ok()
                        .map(|value| mir::ScalarValue::Float(FloatValue::from_f64(value))),
                    _ => {
                        return Err(InterpreterError::new(
                            "parse only supports `int` and `float` in Stage 23",
                        ));
                    }
                };
                self.push_nullable_scalar(ty, value)?;
            }
            EvaluationTask::IntegerTryConvert(target) => {
                let value = self.pop_integer()?.convert(target).ok();
                self.push_nullable_scalar(
                    mir::ScalarType::Integer(target),
                    value.map(mir::ScalarValue::Integer),
                )?;
            }
            EvaluationTask::BuildNullableClassSome(class) => {
                let LocalValue::Class {
                    object,
                    class: actual,
                } = self.pop_local_value()?
                else {
                    return Err(InterpreterError::new(
                        "nullable class payload is not a class",
                    ));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "nullable class payload type mismatch",
                    ));
                }
                self.push_nullable_class(actual, Some(object))?;
            }
            EvaluationTask::BuildValueInterface(vtable) => {
                let value = self.pop_local_value()?;
                if let Some((_, object)) = inline_value::nominal_parts(&value)? {
                    if let Some(object) = object {
                        self.push_error(InterfaceCarrier { object, vtable })?;
                    } else {
                        self.push_nullable_error(
                            self.program.interface_vtables[vtable.0].interface,
                            None,
                        )?;
                    }
                    return Ok(StepOutcome::Continue);
                }
                let collection = match value {
                    LocalValue::Collection(collection) => collection,
                    _ => {
                        return Err(InterpreterError::new(
                            "interface conversion received an incompatible value",
                        ))
                    }
                };
                if !collection.present {
                    self.push_nullable_error(
                        self.program.interface_vtables[vtable.0].interface,
                        None,
                    )?;
                } else {
                    let object = Rc::as_ptr(&collection.entries) as usize;
                    self.interface_collections
                        .entry(object)
                        .or_insert(collection);
                    self.push_error(InterfaceCarrier { object, vtable })?;
                }
            }
            EvaluationTask::BuildInterface(vtable) => {
                let interface = self
                    .program
                    .interface_vtables
                    .get(vtable.0)
                    .ok_or_else(|| InterpreterError::new("MIR interface conversion has no vtable"))?
                    .interface;
                let value = self.pop_local_value()?;
                let (object, class) = match value {
                    LocalValue::Class { object, class }
                    | LocalValue::NullableClass {
                        object: Some(object),
                        class,
                    } => (object, class),
                    LocalValue::NullableClass { object: None, .. } => {
                        self.push_nullable_error(interface, None)?;
                        return Ok(StepOutcome::Continue);
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR Error erasure operand is not a class",
                        ));
                    }
                };
                let vtable = self
                    .program
                    .interface_vtable(mir::ImplementingType::Class(class), interface)
                    .ok_or_else(|| {
                        InterpreterError::new("dynamic class has no checked interface conformance")
                    })?;
                self.push_error(InterfaceCarrier { object, vtable })?;
            }
            EvaluationTask::ConvertInterfaceView {
                interface,
                nullable,
            } => {
                let value = if nullable {
                    self.pop_nullable_error()?
                } else {
                    Some(self.pop_error()?)
                };
                let value = value
                    .map(|value| {
                        let implementing_type =
                            self.program.interface_vtables[value.vtable.0].implementing_type;
                        let vtable = self
                            .program
                            .interface_vtable(implementing_type, interface)
                            .ok_or_else(|| {
                                InterpreterError::new("interface ancestor view is missing")
                            })?;
                        Ok(InterfaceCarrier {
                            object: value.object,
                            vtable,
                        })
                    })
                    .transpose()?;
                if nullable {
                    self.push_nullable_error(interface, value)?;
                } else {
                    self.push_error(value.ok_or_else(|| {
                        InterpreterError::new("non-null interface conversion lost its payload")
                    })?)?;
                }
            }
            EvaluationTask::ErrorMessage => {
                let error = self.pop_error()?;
                let property = self.interface_error_metadata(error)?.message_property;
                let value = self
                    .heap
                    .get(&error.object)
                    .and_then(|object| object.properties.get(property.index))
                    .and_then(Option::as_ref)
                    .and_then(|value| match value {
                        LocalValue::String(value) => Some(value.clone()),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        InterpreterError::new(
                            "MIR Error message descriptor does not project a live string",
                        )
                    })?;
                self.push_string(value)?;
            }
            EvaluationTask::BuildNullableErrorSome(interface) => {
                let value = match self.pop_local_value()? {
                    LocalValue::Error(value) => Some(value),
                    LocalValue::NullableError { value: None, .. } => None,
                    _ => {
                        return Err(InterpreterError::new(
                            "nullable interface conversion produced an incompatible value",
                        ));
                    }
                };
                self.push_nullable_error(interface, value)?;
            }
            EvaluationTask::BuildMixedValue(tag) => {
                let value = self.pop_scalar()?;
                self.push_mixed(MixedValue::Scalar { value, tag })?;
            }
            EvaluationTask::BuildMixedString => {
                let value = self.pop_string()?;
                self.push_mixed(MixedValue::String(value))?;
            }
            EvaluationTask::BuildMixedClass(payload_owned) => {
                let LocalValue::Class { object, .. } = self.pop_local_value()? else {
                    return Err(InterpreterError::new("mixed class payload is not a class"));
                };
                let class = self
                    .heap
                    .get(&object)
                    .map(|value| value.class)
                    .ok_or_else(|| InterpreterError::new("mixed class payload is not allocated"))?;
                self.push_mixed(MixedValue::Class {
                    object,
                    class,
                    owner: Rc::new(Cell::new(1)),
                    payload_owned,
                })?;
            }
            EvaluationTask::BuildMixedPayloadEnum => {
                let value = self.pop_payload_enum()?;
                self.push_mixed(MixedValue::PayloadEnum {
                    value: Box::new(value),
                    owner: Rc::new(Cell::new(1)),
                    payload_owned: true,
                })?;
            }
            EvaluationTask::BuildMixedInterface {
                interface,
                payload_owned,
            } => {
                let value = self.pop_error()?;
                self.push_mixed(MixedValue::Interface {
                    value,
                    interface,
                    owner: Rc::new(Cell::new(1)),
                    payload_owned,
                })?;
            }
            EvaluationTask::BuildMixedFunction(payload_owned) => {
                let LocalValue::Function(value) = self.pop_local_value()? else {
                    return Err(InterpreterError::new(
                        "mixed function payload is not a function carrier",
                    ));
                };
                self.push_mixed(MixedValue::Function {
                    value,
                    owner: Rc::new(Cell::new(1)),
                    payload_owned,
                })?;
            }
            EvaluationTask::BuildNullableMixedPayloadEnum => {
                let (_, value) = self.pop_nullable_payload_enum()?;
                self.push_nullable_mixed(value.map(|value| MixedValue::PayloadEnum {
                    value: Box::new(value),
                    owner: Rc::new(Cell::new(1)),
                    payload_owned: true,
                }))?;
            }
            EvaluationTask::OwnMixed => {
                let LocalValue::Mixed(mut value) = self.pop_local_value()? else {
                    return Err(InterpreterError::new("owned mixed value is not mixed"));
                };
                retain_mixed_claim(&mut value, mir::MixedOwnership::None);
                self.push_mixed(value)?;
            }
            EvaluationTask::BuildNullableMixedSome => {
                let LocalValue::Mixed(value) = self.pop_local_value()? else {
                    return Err(InterpreterError::new("nullable mixed payload is not mixed"));
                };
                self.push_nullable_mixed((value != MixedValue::Null).then_some(value))?;
            }
            EvaluationTask::WrapNullable(ty) => {
                let value = self.pop_local_value()?;
                self.push_nullable_from_value(ty, value)?;
            }
            EvaluationTask::NullableScalarIsPresent => {
                let (_, value) = self.pop_nullable_scalar()?;
                self.push_scalar(mir::ScalarValue::Bool(value.is_some()))?;
            }
            EvaluationTask::NullableClassIsPresent(owned) => {
                let (class, object) = self.pop_nullable_class()?;
                if let (Some(object), Some(_)) = (object, owned) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Class { object, class });
                }
                self.push_scalar(mir::ScalarValue::Bool(object.is_some()))?;
            }
            EvaluationTask::ClassIs { target, owned } => {
                let (class, object) = self.pop_nullable_class()?;
                if let (Some(object), Some(_)) = (object, owned) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Class { object, class });
                }
                let matches = object.is_some_and(|object| {
                    self.class_value_type(object, class)
                        .is_ok_and(|class| class_is_subtype(self.program, class, target))
                });
                self.push_scalar(mir::ScalarValue::Bool(matches))?;
            }
            EvaluationTask::NullableFunctionIsPresent => {
                let LocalValue::NullableFunction { value, .. } = self.pop_local_value()? else {
                    return Err(InterpreterError::new(
                        "nullable function presence test produced another value type",
                    ));
                };
                let present = value.is_some();
                if let Some(value) = value.filter(|value| value.owns_environment) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Function(value));
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableCollectionIsPresent(owned) => {
                let value = self.pop_collection_value()?;
                let present = value.present;
                if owned.is_some() && present {
                    let mut drops = Vec::new();
                    collect_owned_objects_from_value(
                        LocalValue::Collection(value.assume_non_null()?),
                        &mut drops,
                    );
                    for drop in drops {
                        self.push_owned_drop_task(drop)?;
                    }
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableSharedReferenceIsPresent(owned) => {
                let LocalValue::NullableSharedReference { control, .. } = self.pop_local_value()?
                else {
                    return Err(InterpreterError::new(
                        "nullable shared presence test produced another value type",
                    ));
                };
                let present = control.is_some();
                if owned {
                    if let Some(control) = control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Shared(control));
                    }
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableWeakReferenceIsPresent(owned) => {
                let LocalValue::NullableWeakReference { control, .. } = self.pop_local_value()?
                else {
                    return Err(InterpreterError::new(
                        "nullable weak presence test produced another value type",
                    ));
                };
                let present = control.is_some();
                if owned {
                    if let Some(control) = control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Weak(control));
                    }
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableWritableSharedReferenceIsPresent(owned) => {
                let (control, _) = self.pop_nullable_writable_shared_reference()?;
                let present = control.is_some();
                if owned {
                    if let Some(control) = control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableShared(control));
                    }
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableWritableWeakReferenceIsPresent(owned) => {
                let (control, _) = self.pop_nullable_writable_weak_reference()?;
                let present = control.is_some();
                if owned {
                    if let Some(control) = control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableWeak(control));
                    }
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableSharedReferenceAccessIsPresent { owned, writable } => {
                let LocalValue::NullableSharedReferenceAccess {
                    control,
                    writable: actual_writable,
                    ..
                } = self.pop_local_value()?
                else {
                    return Err(InterpreterError::new(
                        "nullable shared access presence test produced another value type",
                    ));
                };
                if actual_writable != writable {
                    return Err(InterpreterError::new(
                        "nullable shared access presence test changed access type",
                    ));
                }
                let present = control.is_some();
                if owned {
                    if let Some(control) = control {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::SharedAccess { control, writable });
                    }
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableMixedIsPresent(ownership) => {
                let value = self.pop_nullable_mixed()?;
                let present = value.is_some();
                if ownership == mir::MixedOwnership::Owned {
                    self.queue_value_drops(LocalValue::NullableMixed(value))?;
                }
                self.push_scalar(mir::ScalarValue::Bool(present))?;
            }
            EvaluationTask::NullableErrorIsPresent => {
                let value = self.pop_nullable_error()?;
                self.push_scalar(mir::ScalarValue::Bool(value.is_some()))?;
            }
            EvaluationTask::MixedIs { tag, ownership } => {
                let LocalValue::Mixed(value) = self.pop_local_value()? else {
                    return Err(InterpreterError::new(
                        "MIR mixed is expression produced another value type",
                    ));
                };
                let matches = match (&value, tag) {
                    (MixedValue::Class { class, .. }, mir::MixedTag::Class(target)) => {
                        class_is_subtype(self.program, *class, target)
                    }
                    _ => value.tag() == Some(tag),
                };
                if ownership == mir::MixedOwnership::Owned {
                    self.queue_value_drops(LocalValue::Mixed(value))?;
                }
                self.push_scalar(mir::ScalarValue::Bool(matches))?;
            }
            EvaluationTask::AfterIntegerCoalesce(right) => {
                let (_, value) = self.pop_nullable_scalar()?;
                if let Some(mir::ScalarValue::Integer(value)) = value {
                    self.push_scalar(mir::ScalarValue::Integer(value))?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Integer(right));
                }
            }
            EvaluationTask::AfterFloatCoalesce(right) => {
                let (_, value) = self.pop_nullable_scalar()?;
                if let Some(mir::ScalarValue::Float(value)) = value {
                    self.push_scalar(mir::ScalarValue::Float(value))?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Float(right));
                }
            }
            EvaluationTask::AfterBoolCoalesce(right) => {
                let (_, value) = self.pop_nullable_scalar()?;
                if let Some(mir::ScalarValue::Bool(value)) = value {
                    self.push_scalar(mir::ScalarValue::Bool(value))?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Bool(right));
                }
            }
            EvaluationTask::AfterEnumCoalesce(right) => {
                let (_, value) = self.pop_nullable_scalar()?;
                if let Some(mir::ScalarValue::Enum(value)) = value {
                    self.push_scalar(mir::ScalarValue::Enum(value))?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Enum(right));
                }
            }
            EvaluationTask::EnumBackingInt(enum_id) => {
                let mir::ScalarValue::Enum(value) = self.pop_scalar()? else {
                    return Err(InterpreterError::new(
                        "MIR enum backing projection produced another scalar type",
                    ));
                };
                let crate::enums::EnumBackingValue::Int(backing) =
                    enum_backing_in(self.program, enum_id, value)?
                else {
                    return Err(InterpreterError::new(
                        "MIR integer backing projection targets another backing type",
                    ));
                };
                self.push_scalar(mir::ScalarValue::Integer(backing))?;
            }
            EvaluationTask::EnumBackingString(enum_id) => {
                let mir::ScalarValue::Enum(value) = self.pop_scalar()? else {
                    return Err(InterpreterError::new(
                        "MIR enum backing projection produced another scalar type",
                    ));
                };
                let crate::enums::EnumBackingValue::String(backing) =
                    enum_backing_in(self.program, enum_id, value)?
                else {
                    return Err(InterpreterError::new(
                        "MIR string backing projection targets another backing type",
                    ));
                };
                self.push_string(backing)?;
            }
            EvaluationTask::NullableEnumBackingInt(enum_id) => {
                let (_, value) = self.pop_nullable_scalar()?;
                let value = match value {
                    None => None,
                    Some(mir::ScalarValue::Enum(value)) => {
                        let crate::enums::EnumBackingValue::Int(backing) =
                            enum_backing_in(self.program, enum_id, value)?
                        else {
                            return Err(InterpreterError::new(
                                "MIR nullable integer backing projection targets another backing type",
                            ));
                        };
                        Some(mir::ScalarValue::Integer(backing))
                    }
                    Some(_) => {
                        return Err(InterpreterError::new(
                            "MIR nullable enum backing projection produced another scalar type",
                        ));
                    }
                };
                self.push_nullable_scalar(mir::ScalarType::Integer(IntegerType::Int64), value)?;
            }
            EvaluationTask::NullableEnumBackingString(enum_id) => {
                let (_, value) = self.pop_nullable_scalar()?;
                let value = match value {
                    None => None,
                    Some(mir::ScalarValue::Enum(value)) => {
                        let crate::enums::EnumBackingValue::String(backing) =
                            enum_backing_in(self.program, enum_id, value)?
                        else {
                            return Err(InterpreterError::new(
                                "MIR nullable string backing projection targets another backing type",
                            ));
                        };
                        Some(backing.into())
                    }
                    Some(_) => {
                        return Err(InterpreterError::new(
                            "MIR nullable enum backing projection produced another scalar type",
                        ));
                    }
                };
                self.push_nullable_string(value)?;
            }
            EvaluationTask::AfterStringCoalesce(right) => {
                if let Some(value) = self.pop_nullable_string()? {
                    self.push_string(value)?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::String(right));
                }
            }
            EvaluationTask::AfterNullableScalarCoalesce(right) => {
                let (ty, value) = self.pop_nullable_scalar()?;
                if ty != right.ty() {
                    return Err(InterpreterError::new(
                        "MIR nullable scalar coalesce changed type identity",
                    ));
                }
                if value.is_some() {
                    self.push_nullable_scalar(ty, value)?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::NullableScalar(right));
                }
            }
            EvaluationTask::AfterNullableStringCoalesce(right) => {
                if let Some(value) = self.pop_nullable_string()? {
                    self.push_nullable_string(Some(value))?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::NullableString(right));
                }
            }
            EvaluationTask::AfterClassCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (class, object) = self.pop_nullable_class()?;
                if let Some(object) = object {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Class { object, class });
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::Class { object, class });
                } else {
                    let owned = (!transfer).then(|| right.owned_temporary_class()).flatten();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishClassCoalesceRight(owned));
                    frame.tasks.push(EvaluationTask::Class(right));
                }
            }
            EvaluationTask::FinishClassCoalesceRight(owned) => {
                let LocalValue::Class { object, class } = self.pop_local_value()? else {
                    return Err(InterpreterError::new(
                        "class coalesce fallback produced another value type",
                    ));
                };
                if owned.is_some() {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Class { object, class });
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class { object, class });
            }
            EvaluationTask::AfterNullableClassCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (class, object) = self.pop_nullable_class()?;
                if let Some(object) = object {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Class { object, class });
                    }
                    self.push_nullable_class(class, Some(object))?;
                } else {
                    let owned = (!transfer).then(|| right.owned_temporary_class()).flatten();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishNullableClassCoalesceRight(owned));
                    frame.tasks.push(EvaluationTask::NullableClass(right));
                }
            }
            EvaluationTask::AfterNullableMixedCoalesce {
                right,
                left_ownership,
            } => {
                let mut value = self.pop_nullable_mixed()?;
                if let Some(present) = value.as_mut() {
                    retain_mixed_claim(present, left_ownership);
                    self.push_nullable_mixed(value)?;
                } else {
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::OwnNullableMixed(right.ownership()));
                    frame.tasks.push(EvaluationTask::NullableMixed(right));
                }
            }
            EvaluationTask::OwnNullableMixed(ownership) => {
                let mut value = self.pop_nullable_mixed()?;
                if let Some(value) = value.as_mut() {
                    retain_mixed_claim(value, ownership);
                }
                self.push_nullable_mixed(value)?;
            }
            EvaluationTask::FinishNullableClassCoalesceRight(owned) => {
                let (class, object) = self.pop_nullable_class()?;
                if let (Some(object), Some(_)) = (object, owned) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Class { object, class });
                }
                self.push_nullable_class(class, object)?;
            }
            EvaluationTask::AfterSharedCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let value = self.pop_local_value()?;
                let LocalValue::NullableSharedReference { control, class } = value else {
                    return Err(InterpreterError::new(
                        "shared coalesce left operand was not a nullable shared reference",
                    ));
                };
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Shared(control.clone()));
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::SharedReference { control, class });
                } else {
                    let right_owned = !transfer && right.owned_temporary().is_some();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishSharedCoalesceRight(right_owned));
                    frame.tasks.push(EvaluationTask::SharedReference(right));
                }
            }
            EvaluationTask::FinishSharedCoalesceRight(owned) => {
                let LocalValue::SharedReference { control, class } = self.pop_local_value()? else {
                    return Err(InterpreterError::new(
                        "shared coalesce fallback produced another value type",
                    ));
                };
                if owned {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Shared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReference { control, class });
            }
            EvaluationTask::AfterNullableSharedCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (class, control) = self.pop_nullable_shared_reference()?;
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Shared(control.clone()));
                    }
                    self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableSharedReference {
                            control: Some(control),
                            class,
                        },
                    );
                } else {
                    let right_owned = !transfer && right.owned_temporary().is_some();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishNullableSharedCoalesceRight(
                            right_owned,
                        ));
                    frame
                        .tasks
                        .push(EvaluationTask::NullableSharedReference(right));
                }
            }
            EvaluationTask::FinishNullableSharedCoalesceRight(owned) => {
                let (class, control) = self.pop_nullable_shared_reference()?;
                if let (Some(control), true) = (&control, owned) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Shared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference { control, class });
            }
            EvaluationTask::AfterWeakCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let value = self.pop_local_value()?;
                let LocalValue::NullableWeakReference { control, class } = value else {
                    return Err(InterpreterError::new(
                        "weak coalesce left operand was not a nullable weak reference",
                    ));
                };
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Weak(control.clone()));
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::WeakReference { control, class });
                } else {
                    let right_owned = !transfer && right.owned_temporary().is_some();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishWeakCoalesceRight(right_owned));
                    frame.tasks.push(EvaluationTask::WeakReference(right));
                }
            }
            EvaluationTask::FinishWeakCoalesceRight(owned) => {
                let LocalValue::WeakReference { control, class } = self.pop_local_value()? else {
                    return Err(InterpreterError::new(
                        "weak coalesce fallback produced another value type",
                    ));
                };
                if owned {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Weak(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WeakReference { control, class });
            }
            EvaluationTask::AfterNullableWeakCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (class, control) = self.pop_nullable_weak_reference()?;
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Weak(control.clone()));
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::NullableWeakReference {
                            control: Some(control),
                            class,
                        });
                } else {
                    let right_owned = !transfer && right.owned_temporary().is_some();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishNullableWeakCoalesceRight(right_owned));
                    frame
                        .tasks
                        .push(EvaluationTask::NullableWeakReference(right));
                }
            }
            EvaluationTask::FinishNullableWeakCoalesceRight(owned) => {
                let (class, control) = self.pop_nullable_weak_reference()?;
                if let (Some(control), true) = (&control, owned) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::Weak(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWeakReference { control, class });
            }
            EvaluationTask::AfterWritableSharedCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (control, payload) = self.pop_nullable_writable_shared_reference()?;
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableShared(control.clone()));
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::WritableSharedReference { control, payload });
                } else {
                    let right_owned = !transfer && right.owned_temporary();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishWritableSharedCoalesceRight(
                            right_owned,
                        ));
                    frame
                        .tasks
                        .push(EvaluationTask::WritableSharedReference(right));
                }
            }
            EvaluationTask::FinishWritableSharedCoalesceRight(owned) => {
                let (control, payload) = self.pop_writable_shared_reference()?;
                if owned {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableShared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableSharedReference { control, payload });
            }
            EvaluationTask::AfterNullableWritableSharedCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (control, payload) = self.pop_nullable_writable_shared_reference()?;
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableShared(control.clone()));
                    }
                    self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableWritableSharedReference {
                            control: Some(control),
                            payload,
                        },
                    );
                } else {
                    let right_owned = !transfer && right.owned_temporary();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishNullableWritableSharedCoalesceRight(
                            right_owned,
                        ));
                    frame
                        .tasks
                        .push(EvaluationTask::NullableWritableSharedReference(right));
                }
            }
            EvaluationTask::FinishNullableWritableSharedCoalesceRight(owned) => {
                let (control, payload) = self.pop_nullable_writable_shared_reference()?;
                if let (Some(control), true) = (&control, owned) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableShared(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableSharedReference { control, payload });
            }
            EvaluationTask::AfterWritableWeakCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (control, payload) = self.pop_nullable_writable_weak_reference()?;
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableWeak(control.clone()));
                    }
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::WritableWeakReference { control, payload });
                } else {
                    let right_owned = !transfer && right.owned_temporary();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishWritableWeakCoalesceRight(right_owned));
                    frame
                        .tasks
                        .push(EvaluationTask::WritableWeakReference(right));
                }
            }
            EvaluationTask::FinishWritableWeakCoalesceRight(owned) => {
                let (control, payload) = self.pop_writable_weak_reference()?;
                if owned {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableWeak(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableWeakReference { control, payload });
            }
            EvaluationTask::AfterNullableWritableWeakCoalesce {
                right,
                left_owned,
                transfer,
            } => {
                let (control, payload) = self.pop_nullable_writable_weak_reference()?;
                if let Some(control) = control {
                    if left_owned && !transfer {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::WritableWeak(control.clone()));
                    }
                    self.current_frame_mut()?.values.push(
                        EvaluationValue::NullableWritableWeakReference {
                            control: Some(control),
                            payload,
                        },
                    );
                } else {
                    let right_owned = !transfer && right.owned_temporary();
                    let frame = self.current_frame_mut()?;
                    frame
                        .tasks
                        .push(EvaluationTask::FinishNullableWritableWeakCoalesceRight(
                            right_owned,
                        ));
                    frame
                        .tasks
                        .push(EvaluationTask::NullableWritableWeakReference(right));
                }
            }
            EvaluationTask::FinishNullableWritableWeakCoalesceRight(owned) => {
                let (control, payload) = self.pop_nullable_writable_weak_reference()?;
                if let (Some(control), true) = (&control, owned) {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .push(OwnedDrop::WritableWeak(control.clone()));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableWeakReference { control, payload });
            }
            EvaluationTask::AfterNullSafeProperty {
                property,
                result,
                owned_receiver,
            } => {
                let (class, object) = self.pop_nullable_class()?;
                if let Some(object) = object {
                    if owned_receiver.is_some() {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Class { object, class });
                    }
                    let value = self.read_object_property(object, property)?;
                    self.push_nullable_from_value(result, value)?;
                    self.current_frame_mut()?
                        .values
                        .set_place(Some(InterpreterPlace {
                            storage: InterpreterPlaceStorage::ObjectProperty { object, property },
                            ty: result,
                            payload_projection: None,
                        }));
                } else {
                    self.push_null(result)?;
                }
            }
            EvaluationTask::AfterNullSafeCall {
                function,
                args,
                result,
                owned_receiver,
                call_site,
            } => {
                let receiver_place = self.current_frame()?.values.place();
                let (class, object) = self.pop_nullable_class()?;
                if let Some(object) = object {
                    if owned_receiver.is_some()
                        && function_in(self.program, function)?.receiver_mode
                            != Some(mir::ReceiverMode::Consuming)
                    {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Class { object, class });
                    }
                    self.queue_null_safe_call(object, class, function, args, result, call_site)?;
                    self.current_frame_mut()?.values.set_place(receiver_place);
                } else {
                    self.push_null(result)?;
                }
            }
            EvaluationTask::AfterNullSafeStatementCall {
                function,
                args,
                owned_receiver,
                call_site,
            } => {
                let receiver_place = self.current_frame()?.values.place();
                let (class, object) = self.pop_nullable_class()?;
                if let Some(object) = object {
                    if owned_receiver.is_some()
                        && function_in(self.program, function)?.receiver_mode
                            != Some(mir::ReceiverMode::Consuming)
                    {
                        self.current_frame_mut()?
                            .statement_temporary_drops
                            .push(OwnedDrop::Class { object, class });
                    }
                    self.queue_null_safe_statement_call(object, class, function, args, call_site)?;
                    self.current_frame_mut()?.values.set_place(receiver_place);
                }
            }
            EvaluationTask::NullableStringCompare(op) => {
                let right = self.pop_nullable_string()?;
                let left = self.pop_nullable_string()?;
                let result = match op {
                    mir::CompareOp::Equal => left == right,
                    mir::CompareOp::NotEqual => left != right,
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR ordered nullable-string comparison is invalid",
                        ));
                    }
                };
                self.push_scalar(mir::ScalarValue::Bool(result))?;
            }
            EvaluationTask::Format(format) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildFormat(format.clone()));
                for argument in format.arguments.into_iter().rev() {
                    match argument {
                        mir::FormatArgument::Value(value) => {
                            frame.tasks.push(EvaluationTask::Value(value));
                        }
                        mir::FormatArgument::String(value)
                        | mir::FormatArgument::ClassDisplay(value) => {
                            frame.tasks.push(EvaluationTask::String(value));
                        }
                    }
                }
            }
            EvaluationTask::BuildFormat(format) => {
                let values = self.take_evaluation_values(format.arguments.len())?;
                self.push_string(render_format(&format, &values)?)?;
            }
            EvaluationTask::FinishCheckedIo {
                operation,
                result,
                error,
                success,
                failure,
                span,
            } => {
                return self.finish_checked_io(operation, result, error, success, failure, span);
            }
            EvaluationTask::ReadLine(prompt_span) => {
                let prompt = self.pop_string()?;
                if !prompt.is_empty() {
                    self.io_trace.prompt_writes += 1;
                    match self.io_faults.prompt_write {
                        Some(MirIoWriteFailure::BrokenPipe) => {
                            return Ok(StepOutcome::CleanExit);
                        }
                        Some(MirIoWriteFailure::Other) => {
                            return self.runtime_panic_step_at("P1407", prompt_span);
                        }
                        None => {}
                    }
                    self.stdout.extend_from_slice(prompt.as_bytes());
                }
                self.io_trace.stdout_flushes += 1;
                match self.io_faults.stdout_flush {
                    Some(MirIoWriteFailure::BrokenPipe) => {
                        return Ok(StepOutcome::CleanExit);
                    }
                    Some(MirIoWriteFailure::Other) => {
                        return self.runtime_panic_step_at("P1407", prompt_span);
                    }
                    None => {}
                }
                self.io_trace.stdin_line_reads += 1;
                if self.io_faults.stdin_line_read {
                    return self.runtime_panic_step_at("P1403", prompt_span);
                }
                self.demand_input(host::InputDemand::Line);
                if self.stdin_cursor == self.stdin.len() {
                    self.push_nullable_string(None)?;
                } else {
                    let remaining = &self.stdin[self.stdin_cursor..];
                    let newline = remaining.iter().position(|byte| *byte == b'\n');
                    let consumed = newline.map_or(remaining.len(), |index| index + 1);
                    let mut line_length = newline.unwrap_or(remaining.len());
                    if line_length != 0 && remaining[line_length - 1] == b'\r' {
                        line_length -= 1;
                    }
                    let Ok(line) = core::str::from_utf8(&remaining[..line_length]) else {
                        return self.runtime_panic_step_at("P1404", prompt_span);
                    };
                    if self.io_faults.line_allocation {
                        return self.runtime_panic_step_at("P1206", prompt_span);
                    }
                    let line = line.to_string();
                    self.stdin_cursor += consumed;
                    self.push_nullable_string(Some(line.into()))?;
                }
            }
            EvaluationTask::AllocateBytes(collection, length_span) => {
                let LocalValue::Scalar(mir::ScalarValue::Integer(length)) =
                    self.pop_local_value()?
                else {
                    return Err(InterpreterError::new(
                        "MIR Bytes allocation length produced another value type",
                    ));
                };
                if length.ty != IntegerType::Int64 {
                    return Err(InterpreterError::new(
                        "MIR Bytes allocation length is not canonical int",
                    ));
                }
                let length = length.signed_value();
                if length < 0 {
                    return self.runtime_panic_step_with_facts_at(
                        "P1303",
                        length_span,
                        vec![RuntimeFact {
                            name: doria_diagnostic_catalogue::BYTE_BUFFER_LENGTH_FACT.to_string(),
                            value: RuntimeFactValue::Signed(length as i64),
                        }],
                    );
                }
                let Ok(length) = usize::try_from(length) else {
                    return self.runtime_panic_step_at("P1302", length_span);
                };
                let mut entries = Vec::new();
                if entries.try_reserve_exact(length).is_err() {
                    return self.runtime_panic_step_at("P1302", length_span);
                }
                let zero = IntegerValue::from_u128(IntegerType::UInt8, 0).expect("zero fits uint8");
                entries.resize(
                    length,
                    (None, LocalValue::Scalar(mir::ScalarValue::Integer(zero))),
                );
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::new(
                        collection, entries,
                    )));
            }
            EvaluationTask::ForeignString { collection, span } => {
                let text = self.pop_string()?;
                let definition = self
                    .program
                    .collection_types
                    .get(collection.0)
                    .ok_or_else(|| InterpreterError::new("foreign string type does not exist"))?;
                let mir::CollectionKind::ForeignString(encoding) = definition.kind else {
                    return Err(InterpreterError::new(
                        "MIR foreign string construction builds another collection",
                    ));
                };
                let value = if text.as_bytes().contains(&0) {
                    match span {
                        Some(span) => {
                            return self.runtime_panic_step_at(
                                crate::foreign::INTERIOR_NUL_PANIC_CODE,
                                span,
                            )
                        }
                        None => None,
                    }
                } else {
                    let unit = |ty: IntegerType, value: u128| {
                        (
                            None,
                            LocalValue::Scalar(mir::ScalarValue::Integer(
                                IntegerValue::from_u128(ty, value)
                                    .expect("a code unit fits its width"),
                            )),
                        )
                    };
                    let entries = match encoding {
                        crate::foreign::ForeignStringEncoding::Utf8 => text
                            .as_bytes()
                            .iter()
                            .map(|byte| unit(IntegerType::UInt8, u128::from(*byte)))
                            .collect(),
                        crate::foreign::ForeignStringEncoding::Utf16 => text
                            .encode_utf16()
                            .map(|code| unit(IntegerType::UInt16, u128::from(code)))
                            .collect(),
                    };
                    Some(CollectionValue::new(collection, entries))
                };
                let value = match span {
                    Some(_) => value.ok_or_else(|| {
                        InterpreterError::new("a panicking foreign string construction is present")
                    })?,
                    None => CollectionValue::nullable(collection, value),
                };
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(value));
            }
            EvaluationTask::ReadFileBytes(collection, path_span) => {
                let path = self.pop_string()?;
                if path.as_bytes().contains(&0) {
                    return self.runtime_panic_step_at("P1405", path_span);
                }
                let Some(contents) = self.files.get(path.as_ref()).cloned() else {
                    return self.runtime_panic_step_at("P1401", path_span);
                };
                self.push_byte_collection(collection, &contents)?;
            }
            EvaluationTask::WriteStderr => {
                let value = self.pop_string()?;
                self.stderr.extend_from_slice(value.as_bytes());
            }
            EvaluationTask::StringConcat(count) => {
                let mut parts = Vec::with_capacity(count);
                for _ in 0..count {
                    parts.push(self.pop_string()?);
                }
                parts.reverse();
                self.push_string(parts.concat())?;
            }
            EvaluationTask::StringIntrinsic {
                kind,
                result,
                argument_count,
                span,
                argument_spans,
            } => {
                let mut arguments = Vec::with_capacity(argument_count);
                for _ in 0..argument_count {
                    arguments.push(self.pop_local_value()?);
                }
                arguments.reverse();
                if let Some(event) =
                    self.execute_string_intrinsic(kind, result, arguments, span, &argument_spans)?
                {
                    return Ok(StepOutcome::RuntimePanic(event));
                }
            }
            EvaluationTask::StringDisplay => {
                let value = self.pop_scalar()?;
                self.push_string(display_scalar(value)?)?;
            }
            EvaluationTask::StringCompare(op) => {
                let right = self.pop_string()?;
                let left = self.pop_string()?;
                let ordering = left.as_bytes().cmp(right.as_bytes());
                let result = match op {
                    mir::CompareOp::Equal => ordering.is_eq(),
                    mir::CompareOp::NotEqual => !ordering.is_eq(),
                    mir::CompareOp::Less => ordering.is_lt(),
                    mir::CompareOp::LessEqual => !ordering.is_gt(),
                    mir::CompareOp::Greater => ordering.is_gt(),
                    mir::CompareOp::GreaterEqual => !ordering.is_lt(),
                };
                self.push_scalar(mir::ScalarValue::Bool(result))?;
            }
            EvaluationTask::Echo => {
                let value = self.pop_string()?;
                self.stdout.extend_from_slice(value.as_bytes());
            }
            EvaluationTask::PanicString(span) => {
                let message = self.pop_string()?.to_string();
                return Ok(StepOutcome::RuntimePanic(RuntimePanicEvent {
                    code: "P1000",
                    operation_span: span,
                    primary_span: span,
                    facts: vec![RuntimeFact {
                        name: "message".to_string(),
                        value: RuntimeFactValue::StaticString(message.clone()),
                    }],
                    explanation: None,
                }));
            }
            EvaluationTask::Integer(expression) => self.expand_integer_expression(expression)?,
            EvaluationTask::IntegerUnary { op, span } => {
                let operand = self.pop_integer()?;
                let value = match eval_unary(op, operand) {
                    Ok(value) => value,
                    Err(panic) => {
                        return Ok(StepOutcome::RuntimePanic(Self::integer_panic_event(
                            panic, span,
                        )));
                    }
                };
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Scalar(mir::ScalarValue::Integer(value)));
            }
            EvaluationTask::IntegerBinary {
                op,
                span,
                right_span,
            } => {
                let right = self.pop_integer()?;
                let left = self.pop_integer()?;
                let value = match eval_binary(op, left, right) {
                    Ok(value) => value,
                    Err(panic) => {
                        let primary_span = match panic {
                            IntegerPanic::DivisionByZero
                            | IntegerPanic::RemainderByZero
                            | IntegerPanic::ShiftCountOutOfRange => right_span,
                            _ => span,
                        };
                        let mut event = Self::integer_panic_event(panic, span);
                        event.primary_span = primary_span;
                        return Ok(StepOutcome::RuntimePanic(event));
                    }
                };
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Scalar(mir::ScalarValue::Integer(value)));
            }
            EvaluationTask::IntegerConvert {
                target,
                operation_span,
                primary_span,
                code,
            } => {
                let value = match self.pop_integer()?.convert(target) {
                    Ok(value) => value,
                    Err(panic) => {
                        let mut event = Self::integer_panic_event(panic, operation_span);
                        event.code = code;
                        event.primary_span = primary_span;
                        return Ok(StepOutcome::RuntimePanic(event));
                    }
                };
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Scalar(mir::ScalarValue::Integer(value)));
            }
            EvaluationTask::FloatToInt {
                operation_span,
                primary_span,
            } => {
                let value = self.pop_float()?;
                let Some(value) = value.to_i64_checked() else {
                    return Ok(StepOutcome::RuntimePanic(RuntimePanicEvent {
                        code: "P1110",
                        operation_span,
                        primary_span,
                        facts: Vec::new(),
                        explanation: None,
                    }));
                };
                self.push_scalar(mir::ScalarValue::Integer(
                    IntegerValue::from_i128(IntegerType::Int64, value as i128)
                        .expect("i64 always fits canonical int"),
                ))?;
            }
            EvaluationTask::Float(expression) => self.expand_float_expression(expression)?,
            EvaluationTask::FloatNegate => {
                let value = self.pop_float()?.negate();
                self.push_scalar(mir::ScalarValue::Float(value))?;
            }
            EvaluationTask::FloatBinary(op) => {
                let right = self.pop_float()?;
                let left = self.pop_float()?;
                let value = match op {
                    mir::FloatBinaryOp::Add => left.add(right),
                    mir::FloatBinaryOp::Subtract => left.subtract(right),
                    mir::FloatBinaryOp::Multiply => left.multiply(right),
                    mir::FloatBinaryOp::Divide => left.divide(right),
                };
                self.push_scalar(mir::ScalarValue::Float(value))?;
            }
            EvaluationTask::IntToFloat => {
                let value = self.pop_integer()?;
                if value.ty != IntegerType::Int64 {
                    return Err(InterpreterError::new(
                        "MIR Int::toFloat operand is not canonical int",
                    ));
                }
                self.push_scalar(mir::ScalarValue::Float(FloatValue::from_f64(
                    value.signed_value() as f64,
                )))?;
            }
            EvaluationTask::Bool(condition) => self.expand_bool_expression(condition)?,
            EvaluationTask::Compare(op) => {
                let right = self.pop_scalar()?;
                let left = self.pop_scalar()?;
                let value = eval_compare(op, left, right)?;
                self.push_scalar(mir::ScalarValue::Bool(value))?;
            }
            EvaluationTask::PayloadEnumCompare(op) => {
                let right = self.pop_payload_enum()?;
                let left = self.pop_payload_enum()?;
                let equal = payload_enum_values_equal(self.program, &left, &right)?;
                self.push_scalar(mir::ScalarValue::Bool(equality_result(op, equal)?))?;
            }
            EvaluationTask::NullablePayloadEnumCompare(op) => {
                let (right_ty, right) = self.pop_nullable_payload_enum()?;
                let (left_ty, left) = self.pop_nullable_payload_enum()?;
                if left_ty != right_ty {
                    return Err(InterpreterError::new(
                        "MIR nullable payload enum comparison changes enum type",
                    ));
                }
                let equal = match (&left, &right) {
                    (None, None) => true,
                    (Some(left), Some(right)) => {
                        payload_enum_values_equal(self.program, left, right)?
                    }
                    (None, Some(_)) | (Some(_), None) => false,
                };
                self.push_scalar(mir::ScalarValue::Bool(equality_result(op, equal)?))?;
            }
            EvaluationTask::NullablePayloadEnumIsPresent => {
                let (_, value) = self.pop_nullable_payload_enum()?;
                self.push_scalar(mir::ScalarValue::Bool(value.is_some()))?;
            }
            EvaluationTask::Not => {
                let value = !self.pop_bool()?;
                self.push_scalar(mir::ScalarValue::Bool(value))?;
            }
            EvaluationTask::AfterAnd(right) => {
                if self.pop_bool()? {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Bool(right));
                } else {
                    self.push_scalar(mir::ScalarValue::Bool(false))?;
                }
            }
            EvaluationTask::AfterOr(right) => {
                if self.pop_bool()? {
                    self.push_scalar(mir::ScalarValue::Bool(true))?;
                } else {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::Bool(right));
                }
            }
            EvaluationTask::Xor => {
                let right = self.pop_bool()?;
                let left = self.pop_bool()?;
                self.push_scalar(mir::ScalarValue::Bool(left ^ right))?;
            }
            EvaluationTask::Invoke {
                function,
                argument_count,
                argument_places,
                expectation,
                temporary_arg_drops,
                call_site,
            } => {
                let argument_places =
                    self.evaluated_argument_places(argument_count, argument_places)?;
                let args = self.take_call_arguments(argument_count)?;
                self.set_active_panic_site(call_site)?;
                let function = self.resolve_virtual_function(function, &args)?;
                let mut drops = Vec::new();
                for index in temporary_arg_drops {
                    collect_owned_objects_from_value(args[index].clone(), &mut drops);
                }
                if !drops.is_empty() {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .extend(drops);
                }
                self.push_frame(
                    function,
                    &args,
                    &argument_places,
                    Some(expectation),
                    Some(call_site),
                )?;
            }
            EvaluationTask::InvokeChecked {
                function,
                argument_count,
                argument_places,
                continuation,
                temporary_arg_drops,
                call_site,
            } => {
                let argument_places =
                    self.evaluated_argument_places(argument_count, argument_places)?;
                let args = self.take_call_arguments(argument_count)?;
                self.set_active_panic_site(call_site)?;
                let function = self.resolve_virtual_function(function, &args)?;
                let mut drops = Vec::new();
                for index in temporary_arg_drops {
                    collect_owned_objects_from_value(args[index].clone(), &mut drops);
                }
                if !drops.is_empty() {
                    self.current_frame_mut()?
                        .statement_temporary_drops
                        .extend(drops);
                }
                self.push_checked_frame(
                    function,
                    &args,
                    &argument_places,
                    continuation,
                    call_site,
                )?;
            }
            EvaluationTask::InvokeIndirect {
                interface_entry,
                function_type,
                invocation_mode,
                argument_count,
                argument_places,
                result,
                continuation,
                call_site,
            } => {
                let argument_places =
                    self.evaluated_argument_places(argument_count, argument_places)?;
                self.set_active_panic_site(call_site)?;
                if let Some(entry) = interface_entry {
                    let values = self.take_call_arguments(argument_count)?;
                    self.push_frame(entry, &values, &argument_places, None, Some(call_site))?;
                    self.current_frame_mut()?.indirect_continuation = Some((result, continuation));
                    return Ok(StepOutcome::Continue);
                }
                let mut values = self.take_call_arguments(argument_count + 1)?;
                let callee = values.remove(0);
                self.push_indirect_frame(
                    callee,
                    function_type,
                    invocation_mode,
                    &values,
                    &argument_places,
                    Some((result, continuation)),
                    None,
                    call_site,
                )?;
            }
            EvaluationTask::InvokeCheckedIndirect {
                interface_entry,
                function_type,
                invocation_mode,
                argument_count,
                argument_places,
                continuation,
                call_site,
            } => {
                let argument_places =
                    self.evaluated_argument_places(argument_count, argument_places)?;
                self.set_active_panic_site(call_site)?;
                if let Some(entry) = interface_entry {
                    let values = self.take_call_arguments(argument_count)?;
                    self.push_checked_frame(
                        entry,
                        &values,
                        &argument_places,
                        continuation,
                        call_site,
                    )?;
                    return Ok(StepOutcome::Continue);
                }
                let mut values = self.take_call_arguments(argument_count + 1)?;
                let callee = values.remove(0);
                self.push_indirect_frame(
                    callee,
                    function_type,
                    invocation_mode,
                    &values,
                    &argument_places,
                    None,
                    Some(continuation),
                    call_site,
                )?;
            }
            EvaluationTask::FinishStatement => {
                let drops =
                    std::mem::take(&mut self.current_frame_mut()?.statement_temporary_drops);
                if !drops.is_empty() {
                    self.current_frame_mut()?
                        .tasks
                        .push(EvaluationTask::DropTemporaryValues(drops));
                }
            }
            EvaluationTask::DropTemporaryValues(drops) => {
                for drop in drops {
                    self.push_owned_drop_task(drop)?;
                }
            }
            EvaluationTask::AssignOrigin { target, origin } => {
                // The assignment has already installed any dynamic call-result
                // place, or cleared the previous alias. An explicit MIR place
                // overrides that only when the initializer denotes one.
                if origin.is_some() {
                    self.current_frame_mut()?.local_origins[target.0] = origin;
                }
            }
            EvaluationTask::Assign(target) => {
                let place = self.current_frame()?.values.place();
                let value = self.pop_local_value()?;
                let function = function_in(self.program, self.current_frame()?.function)?;
                self.assign_result_origin(function, target, place)?;
                let owned = local_in(function, target)?.owned;
                let writable_origin = function
                    .is_writable_borrowed_place(target)
                    .then_some(self.current_frame()?.local_origins[target.0])
                    .flatten();
                let old = assign_local(
                    self.program,
                    &function.locals,
                    &mut self.current_frame_mut()?.locals,
                    target,
                    value,
                )?;
                if let Some(origin) = writable_origin {
                    let current = self.current_frame()?.locals[target.0]
                        .as_ref()
                        .expect("assigned writable parameter remains initialized")
                        .clone();
                    let replaced = self.write_place(origin, current.clone())?;
                    if self.project_place_value(replaced.clone(), origin.ty)? != current {
                        self.queue_value_drops(replaced)?;
                    }
                }
                if owned {
                    if let Some(value) = old {
                        self.queue_value_drops(value)?;
                    }
                }
            }
            EvaluationTask::AssignGroup(targets) => {
                let place = self.current_frame()?.values.place();
                let value = self.pop_local_value()?;
                let function = function_in(self.program, self.current_frame()?.function)?;
                for (index, target) in targets.into_iter().enumerate() {
                    if index > 0 {
                        inline_value::retain_owned_claims(&mut self.cancellation_states, &value)?;
                    }
                    self.assign_result_origin(function, target, place)?;
                    let old = assign_local(
                        self.program,
                        &function.locals,
                        &mut self.current_frame_mut()?.locals,
                        target,
                        value.clone(),
                    )?;
                    if old.is_some() {
                        return Err(InterpreterError::new(
                            "grouped local initializer targets an initialized local",
                        ));
                    }
                }
            }
            EvaluationTask::AssignStatic(target) => {
                let value = self.pop_local_value()?;
                let slot = self.statics.get_mut(target.0).ok_or_else(|| {
                    InterpreterError::new(format!("MIR static{} does not exist", target.0))
                })?;
                *slot = value;
            }
            EvaluationTask::AssignProperty {
                object,
                property,
                kind,
            } => {
                let value = self.pop_local_value()?;
                if let Some(old) = self.assign_property(object, property, value, kind)? {
                    self.queue_value_drops(old)?;
                }
            }
            EvaluationTask::DropClass(local) => {
                self.drop_class_local(local)?;
            }
            EvaluationTask::DropShared(local) => {
                self.drop_shared_local(local, false)?;
            }
            EvaluationTask::DropWeak(local) => {
                self.drop_shared_local(local, true)?;
            }
            EvaluationTask::DropWritableShared(local) => {
                self.drop_writable_shared_local(local, WritableDropKind::Strong)?;
            }
            EvaluationTask::DropWritableWeak(local) => {
                self.drop_writable_shared_local(local, WritableDropKind::Weak)?;
            }
            EvaluationTask::DropSharedAccess(local) => {
                self.drop_writable_shared_local(local, WritableDropKind::Access)?;
            }
            EvaluationTask::ReleaseShared(control) => {
                let payload = {
                    let mut state = control.borrow_mut();
                    if state.strong == 0 {
                        return Err(InterpreterError::new(
                            "MIR released an exhausted strong handle",
                        ));
                    }
                    state.strong -= 1;
                    (state.strong == 0).then(|| state.payload.take()).flatten()
                };
                if let Some(payload) = payload {
                    self.queue_value_drops(payload)?;
                }
            }
            EvaluationTask::ReleaseWeak(control) => {
                let mut state = control.borrow_mut();
                if state.weak == 0 {
                    return Err(InterpreterError::new(
                        "MIR released an exhausted weak handle",
                    ));
                }
                state.weak -= 1;
            }
            EvaluationTask::ReleaseWritableShared(control) => {
                let payload = {
                    let mut state = control.borrow_mut();
                    if state.strong == 0 {
                        return Err(InterpreterError::new(
                            "MIR released an exhausted writable strong handle",
                        ));
                    }
                    state.strong -= 1;
                    (state.strong == 0).then(|| state.payload.take()).flatten()
                };
                if let Some(payload) = payload {
                    self.queue_value_drops(payload)?;
                }
            }
            EvaluationTask::ReleaseWritableWeak(control) => {
                let mut state = control.borrow_mut();
                if state.weak == 0 {
                    return Err(InterpreterError::new(
                        "MIR released an exhausted writable weak handle",
                    ));
                }
                state.weak -= 1;
            }
            EvaluationTask::ReleaseSharedAccess { control, writable } => {
                {
                    let mut state = control.borrow_mut();
                    if writable {
                        if !state.writable_access_active {
                            return Err(InterpreterError::new(
                                "MIR released an inactive writable shared access",
                            ));
                        }
                        state.writable_access_active = false;
                    } else {
                        if state.readonly_accesses == 0 {
                            return Err(InterpreterError::new(
                                "MIR released an exhausted readonly shared access",
                            ));
                        }
                        state.readonly_accesses -= 1;
                    }
                }
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::ReleaseWritableShared(control));
            }
            EvaluationTask::DropCollection(local) => {
                self.drop_collection_local(local)?;
            }
            EvaluationTask::DropPayloadEnum(local) => {
                let value = self
                    .current_frame_mut()?
                    .locals
                    .get_mut(local.0)
                    .ok_or_else(|| InterpreterError::new("payload enum local does not exist"))?
                    .take();
                if let Some(value) = value {
                    self.queue_value_drops(value)?;
                }
            }
            EvaluationTask::DropInlineValue(local) => {
                let value = self
                    .current_frame_mut()?
                    .locals
                    .get_mut(local.0)
                    .ok_or_else(|| InterpreterError::new("inline value local does not exist"))?
                    .take();
                match value {
                    Some(LocalValue::Scalar(mir::ScalarValue::Inline(value))) => {
                        self.release_inline_claim(value)?
                    }
                    Some(LocalValue::NullableScalar {
                        value: Some(mir::ScalarValue::Inline(value)),
                        ..
                    }) => self.release_inline_claim(value)?,
                    Some(LocalValue::NullableScalar { value: None, .. }) | None => {}
                    _ => {
                        return Err(InterpreterError::new(
                            "inline cleanup references another value type",
                        ))
                    }
                }
            }
            EvaluationTask::ReleaseInlineValue(value) => self.release_inline_claim(value)?,
            EvaluationTask::RetainInlineClaims => {
                let value = self.pop_local_value()?;
                inline_value::retain_owned_claims(&mut self.cancellation_states, &value)?;
                self.push_local_value(value)?;
            }
            EvaluationTask::DropFunction(local) => {
                let value = self
                    .current_frame_mut()?
                    .locals
                    .get_mut(local.0)
                    .ok_or_else(|| InterpreterError::new("function local does not exist"))?
                    .take();
                match value {
                    Some(LocalValue::Function(value)) => {
                        self.current_frame_mut()?
                            .tasks
                            .push(EvaluationTask::DropFunctionValue(value));
                    }
                    Some(LocalValue::NullableFunction {
                        value: Some(value), ..
                    }) => {
                        self.current_frame_mut()?
                            .tasks
                            .push(EvaluationTask::DropFunctionValue(value));
                    }
                    Some(LocalValue::NullableFunction { value: None, .. }) | None => {}
                    Some(_) => {
                        return Err(InterpreterError::new(
                            "function drop targeted another local type",
                        ));
                    }
                }
            }
            EvaluationTask::DropFunctionValue(value) => self.drop_function_value(value)?,
            EvaluationTask::CollectionClear(local) => {
                self.clear_collection_local(local)?;
            }
            EvaluationTask::ReleaseCollectionView(identity) => {
                self.interface_collections.remove(&identity);
            }
            EvaluationTask::DropObject { object, class } => {
                self.queue_object_drop(object, class)?;
            }
            EvaluationTask::DropObjectPhase { object, class } => {
                self.queue_object_phase(object, class)?;
            }
            EvaluationTask::DropObjectProperties { object, class } => {
                self.queue_object_property_drops(object, class)?;
            }
            EvaluationTask::FreeObject { object, class } => {
                self.free_object(object, class)?;
            }
            EvaluationTask::CleanupFrame => {
                self.cleanup_current_frame()?;
            }
            EvaluationTask::ReturnValue {
                ty: expected,
                place,
            } => {
                let evaluated_place = self.current_frame()?.values.place();
                let value = self.pop_local_value()?;
                if !local_value_matches_type(self.program, expected, &value) {
                    return Err(InterpreterError::new(format!(
                        "MIR return evaluation produced {}, expected {expected}",
                        local_value_type(self.program, &value)
                    )));
                }
                let function = function_in(self.program, self.current_frame()?.function)?;
                self.current_frame_mut()?.returned_place =
                    if expected.borrows_returned_value(function.return_borrow) {
                        let readonly_absent = is_absent_nullable_value(&value)
                            && !function.return_borrow.is_some_and(|borrow| borrow.writable);
                        let place = if readonly_absent {
                            // Absence owns no storage. A callee-local null slot
                            // cannot be its home after that frame returns.
                            Some(InterpreterPlace {
                                storage: InterpreterPlaceStorage::Absent(expected),
                                ty: expected,
                                payload_projection: None,
                            })
                        } else {
                            place.or(evaluated_place)
                        }
                        .ok_or_else(|| {
                            InterpreterError::new("borrowed return value has no source place")
                        })?;
                        Some(InterpreterPlace {
                            ty: expected,
                            ..place
                        })
                    } else {
                        None
                    };
                return self.complete_frame(FunctionOutcome::Value(value));
            }
            EvaluationTask::ReturnVoid => {
                return self.complete_frame(FunctionOutcome::Void);
            }
            EvaluationTask::Branch {
                then_block,
                else_block,
            } => {
                let target = if self.pop_bool()? {
                    then_block
                } else {
                    else_block
                };
                let function = function_in(self.program, self.current_frame()?.function)?;
                self.move_to_block(function, target)?;
            }
        }
        Ok(StepOutcome::Continue)
    }

    fn expand_integer_expression(
        &mut self,
        expression: mir::IntegerExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            // Every foreign call runs in the native companion library
            // (Decision 0148 section 22), which stores a captured code in
            // the shared runtime; before any capture the code is 0.
            mir::IntegerExpression::LastSystemCode => {
                let code = self
                    .companion
                    .as_ref()
                    .map_or(0, companion_host::LoadedCompanion::last_system_code);
                self.push_scalar(mir::ScalarValue::Integer(IntegerValue::from_bits(
                    IntegerType::Int64,
                    code as u64,
                )))?;
            }
            mir::IntegerExpression::InlineWord(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::Inline(inline_value::Task::Word));
                frame
                    .tasks
                    .push(EvaluationTask::Inline(inline_value::Task::Value(*value)));
            }
            mir::IntegerExpression::Use { ty, operand } => {
                if self.queue_collection_scalar_operand(&operand)? {
                    return Ok(());
                }
                let value = self.eval_operand(&operand)?;
                let mir::ScalarValue::Integer(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR integer operand produced another scalar type",
                    ));
                };
                if value.ty != ty {
                    return Err(InterpreterError::new(format!(
                        "MIR operand evaluation produced {}, expression declares {ty}",
                        value.ty
                    )));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Scalar(mir::ScalarValue::Integer(value)));
            }
            mir::IntegerExpression::Unary {
                ty,
                op,
                operand,
                span,
            } => {
                if operand.ty() != ty {
                    return Err(InterpreterError::new(format!(
                        "MIR {ty} unary expression has operand type {}",
                        operand.ty()
                    )));
                }
                if op == mir::IntegerUnaryOp::Negate && !ty.is_signed() {
                    return Err(InterpreterError::new(format!(
                        "MIR unary negation requires a signed integer, got {ty}"
                    )));
                }
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::IntegerUnary { op, span });
                frame.tasks.push(EvaluationTask::Integer(*operand));
            }
            mir::IntegerExpression::Binary {
                ty,
                op,
                left,
                right,
                span,
                right_span,
            } => {
                if left.ty() != ty || right.ty() != ty {
                    return Err(InterpreterError::new(format!(
                        "MIR {ty} binary expression has operand types {} and {}",
                        left.ty(),
                        right.ty()
                    )));
                }
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::IntegerBinary {
                    op,
                    span,
                    right_span,
                });
                frame.tasks.push(EvaluationTask::Integer(*right));
                frame.tasks.push(EvaluationTask::Integer(*left));
            }
            mir::IntegerExpression::Convert {
                ty,
                value,
                span,
                value_span,
                boundary,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::IntegerConvert {
                    target: ty,
                    operation_span: span,
                    primary_span: value_span,
                    code: boundary.map_or(IntegerPanic::ConversionOutOfRange.code(), |_| {
                        crate::foreign::BOUNDARY_CONVERSION_PANIC_CODE
                    }),
                });
                frame.tasks.push(EvaluationTask::Integer(*value));
            }
            mir::IntegerExpression::FloatToInt {
                value,
                span,
                value_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FloatToInt {
                    operation_span: span,
                    primary_span: value_span,
                });
                frame.tasks.push(EvaluationTask::Float(*value));
            }
            mir::IntegerExpression::Call {
                ty,
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::Scalar(mir::ScalarType::Integer(ty))),
                    span,
                )?;
            }
            mir::IntegerExpression::Coalesce { left, right, .. } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterIntegerCoalesce(*right));
                frame.tasks.push(EvaluationTask::NullableScalar(*left));
            }
            mir::IntegerExpression::EnumBacking { enum_id, value } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::EnumBackingInt(enum_id));
                frame.tasks.push(EvaluationTask::Enum(*value));
            }
            mir::IntegerExpression::CopyRegion {
                destination,
                source,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::Copy));
                frame.tasks.push(EvaluationTask::Rvalue(*source));
                frame.tasks.push(EvaluationTask::Rvalue(*destination));
            }
            mir::IntegerExpression::Terminal { call, .. } => {
                let result = self.terminal_call(call)?;
                self.push_scalar(mir::ScalarValue::Integer(result))?;
            }
        }
        Ok(())
    }

    fn expand_enum_expression(
        &mut self,
        expression: mir::EnumExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::EnumExpression::Case(value) => {
                self.push_scalar(mir::ScalarValue::Enum(value))?;
            }
            mir::EnumExpression::Use { enum_id, operand } => {
                if self.queue_collection_scalar_operand(&operand)? {
                    return Ok(());
                }
                let value = self.eval_operand(&operand)?;
                let mir::ScalarValue::Enum(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR enum operand produced another scalar type",
                    ));
                };
                if value.enum_id != enum_id {
                    return Err(InterpreterError::new(
                        "MIR enum operand changed enum identity",
                    ));
                }
                self.push_scalar(mir::ScalarValue::Enum(value))?;
            }
            mir::EnumExpression::Call {
                enum_id,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::Scalar(mir::ScalarType::Enum(enum_id))),
                span,
            )?,
            mir::EnumExpression::Coalesce { left, right, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterEnumCoalesce(*right));
                frame.tasks.push(EvaluationTask::NullableScalar(*left));
            }
        }
        Ok(())
    }

    fn expand_float_expression(
        &mut self,
        expression: mir::FloatExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::FloatExpression::Use { ty, operand } => {
                if self.queue_collection_scalar_operand(&operand)? {
                    return Ok(());
                }
                let value = self.eval_operand(&operand)?;
                let mir::ScalarValue::Float(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR float operand produced another scalar type",
                    ));
                };
                if value.ty != ty {
                    return Err(InterpreterError::new(format!(
                        "MIR float operand produced {}, expected {ty}",
                        value.ty
                    )));
                }
                self.push_scalar(mir::ScalarValue::Float(value))?;
            }
            mir::FloatExpression::Negate { operand, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FloatNegate);
                frame.tasks.push(EvaluationTask::Float(*operand));
            }
            mir::FloatExpression::Binary {
                op, left, right, ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FloatBinary(op));
                frame.tasks.push(EvaluationTask::Float(*right));
                frame.tasks.push(EvaluationTask::Float(*left));
            }
            mir::FloatExpression::IntToFloat { value } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::IntToFloat);
                frame.tasks.push(EvaluationTask::Integer(*value));
            }
            mir::FloatExpression::Call {
                ty,
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::Scalar(mir::ScalarType::Float(ty))),
                    span,
                )?;
            }
            mir::FloatExpression::Coalesce { left, right, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterFloatCoalesce(*right));
                frame.tasks.push(EvaluationTask::NullableScalar(*left));
            }
        }
        Ok(())
    }

    fn expand_bool_expression(
        &mut self,
        condition: mir::BoolExpression,
    ) -> Result<(), InterpreterError> {
        match condition {
            mir::BoolExpression::NullableByteRegionIsPresent(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::IsPresent));
                frame
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::Nullable(
                        *value,
                    )));
            }
            mir::BoolExpression::NominalIs { local, target } => {
                let parts = self.nominal_local_parts(local, false)?;
                let matches = parts.is_some_and(|(_, implementing)| match target {
                    mir::Type::Class(target) => matches!(implementing, mir::ImplementingType::Class(class) if class_is_subtype(self.program, class, target)),
                    mir::Type::Interface(target) => self
                        .program
                        .interface_vtable(implementing, target)
                        .is_some(),
                    _ => false,
                });
                self.push_scalar(mir::ScalarValue::Bool(matches))?;
            }
            mir::BoolExpression::PayloadEnumIsCase {
                local,
                ty,
                case,
                nullable,
            } => {
                let matches = match read_local(&self.current_frame()?.locals, local)? {
                    LocalValue::PayloadEnum(value) if !nullable && value.ty == ty => {
                        value.case == case
                    }
                    LocalValue::NullablePayloadEnum { ty: actual, value }
                        if nullable && *actual == ty =>
                    {
                        value.as_ref().is_some_and(|value| value.case == case)
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR payload-enum case test has an incompatible local",
                        ));
                    }
                };
                self.push_scalar(mir::ScalarValue::Bool(matches))?;
            }
            mir::BoolExpression::CancellationRequested { source } => {
                let requested = self.cancellation_requested(source)?;
                self.push_scalar(mir::ScalarValue::Bool(requested))?;
            }
            mir::BoolExpression::Use { operand } => {
                if self.queue_collection_scalar_operand(&operand)? {
                    return Ok(());
                }
                let value = self.eval_operand(&operand)?;
                if !matches!(value, mir::ScalarValue::Bool(_)) {
                    return Err(InterpreterError::new(
                        "MIR bool operand produced another scalar type",
                    ));
                }
                self.push_scalar(value)?;
            }
            mir::BoolExpression::Compare { op, left, right } => {
                if left.ty() != right.ty() {
                    return Err(InterpreterError::new(format!(
                        "MIR comparison has operand types {} and {}",
                        left.ty(),
                        right.ty()
                    )));
                }
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::Compare(op));
                frame.tasks.push(EvaluationTask::Value(*right));
                frame.tasks.push(EvaluationTask::Value(*left));
            }
            mir::BoolExpression::ClassIdentityCompare {
                op,
                class,
                left,
                right,
            } => {
                let object = |local| match read_local(&self.current_frame()?.locals, local)? {
                    LocalValue::Class {
                        object,
                        class: actual,
                    } if *actual == class => Ok(*object),
                    _ => Err(InterpreterError::new(
                        "MIR class identity comparison has an incompatible local",
                    )),
                };
                let equal = object(left)? == object(right)?;
                let value = match op {
                    mir::CompareOp::Equal => equal,
                    mir::CompareOp::NotEqual => !equal,
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR class identity comparison uses an ordered operator",
                        ));
                    }
                };
                self.push_scalar(mir::ScalarValue::Bool(value))?;
            }
            mir::BoolExpression::StringCompare { op, left, right } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::StringCompare(op));
                frame.tasks.push(EvaluationTask::String(*right));
                frame.tasks.push(EvaluationTask::String(*left));
            }
            mir::BoolExpression::NullableStringCompare { op, left, right } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::NullableStringCompare(op));
                frame.tasks.push(EvaluationTask::NullableString(*right));
                frame.tasks.push(EvaluationTask::NullableString(*left));
            }
            mir::BoolExpression::CollectionEqual { left, right } => {
                let equal = self.byte_collection(left)? == self.byte_collection(right)?;
                self.push_scalar(mir::ScalarValue::Bool(equal))?;
            }
            mir::BoolExpression::NullableScalarIsPresent(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::NullableScalarIsPresent);
                frame.tasks.push(EvaluationTask::NullableScalar(*value));
            }
            mir::BoolExpression::NullableClassIsPresent(value) => {
                let owned = value.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableClassIsPresent(owned));
                frame.tasks.push(EvaluationTask::NullableClass(*value));
            }
            mir::BoolExpression::ClassIs { value, target } => {
                let owned = value.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ClassIs { target, owned });
                frame.tasks.push(EvaluationTask::NullableClass(*value));
            }
            mir::BoolExpression::NullableFunctionIsPresent(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::NullableFunctionIsPresent);
                frame.tasks.push(EvaluationTask::NullableFunction(*value));
            }
            mir::BoolExpression::NullableCollectionIsPresent(value) => {
                let owned = value.owned_temporary_collection();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableCollectionIsPresent(owned));
                frame.tasks.push(EvaluationTask::NullableCollection(*value));
            }
            mir::BoolExpression::NullableSharedReferenceIsPresent(value) => {
                let owned = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReferenceIsPresent(owned));
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReference(*value));
            }
            mir::BoolExpression::NullableWeakReferenceIsPresent(value) => {
                let owned = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableWeakReferenceIsPresent(owned));
                frame
                    .tasks
                    .push(EvaluationTask::NullableWeakReference(*value));
            }
            mir::BoolExpression::NullableWritableSharedReferenceIsPresent(value) => {
                let owned = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReferenceIsPresent(
                        owned,
                    ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReference(*value));
            }
            mir::BoolExpression::NullableWritableWeakReferenceIsPresent(value) => {
                let owned = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableWeakReferenceIsPresent(
                        owned,
                    ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableWeakReference(*value));
            }
            mir::BoolExpression::NullableSharedReferenceAccessIsPresent(value) => {
                let owned = value.owned_temporary();
                let writable = value.writable();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReferenceAccessIsPresent {
                        owned,
                        writable,
                    });
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReferenceAccess(*value));
            }
            mir::BoolExpression::NullableMixedIsPresent(value) => {
                let ownership = value.ownership();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableMixedIsPresent(ownership));
                frame.tasks.push(EvaluationTask::NullableMixed(*value));
            }
            mir::BoolExpression::NullableErrorIsPresent(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::NullableErrorIsPresent);
                frame.tasks.push(EvaluationTask::NullableError(*value));
            }
            mir::BoolExpression::NullablePayloadEnumIsPresent(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullablePayloadEnumIsPresent);
                frame
                    .tasks
                    .push(EvaluationTask::NullablePayloadEnum(*value));
            }
            mir::BoolExpression::NullableForeignAggregateIsPresent(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ForeignAggregate(
                    foreign_aggregate::Task::IsPresent,
                ));
                frame.tasks.push(EvaluationTask::ForeignAggregate(
                    foreign_aggregate::Task::Nullable(*value),
                ));
            }
            mir::BoolExpression::PayloadEnumCompare { op, left, right } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::PayloadEnumCompare(op));
                frame.tasks.push(EvaluationTask::PayloadEnum(*right));
                frame.tasks.push(EvaluationTask::PayloadEnum(*left));
            }
            mir::BoolExpression::NullablePayloadEnumCompare { op, left, right } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullablePayloadEnumCompare(op));
                frame
                    .tasks
                    .push(EvaluationTask::NullablePayloadEnum(*right));
                frame.tasks.push(EvaluationTask::NullablePayloadEnum(*left));
            }
            mir::BoolExpression::MixedIs { mixed, tag } => {
                let ownership = mixed.ownership();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::MixedIs { tag, ownership });
                frame.tasks.push(EvaluationTask::Mixed(*mixed));
            }
            mir::BoolExpression::Not(condition) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::Not);
                frame.tasks.push(EvaluationTask::Bool(*condition));
            }
            mir::BoolExpression::Binary {
                op: mir::BoolBinaryOp::And,
                left,
                right,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterAnd(*right));
                frame.tasks.push(EvaluationTask::Bool(*left));
            }
            mir::BoolExpression::Binary {
                op: mir::BoolBinaryOp::Or,
                left,
                right,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterOr(*right));
                frame.tasks.push(EvaluationTask::Bool(*left));
            }
            mir::BoolExpression::Binary {
                op: mir::BoolBinaryOp::Xor,
                left,
                right,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::Xor);
                frame.tasks.push(EvaluationTask::Bool(*right));
                frame.tasks.push(EvaluationTask::Bool(*left));
            }
            mir::BoolExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::Scalar(mir::ScalarType::Bool)),
                    span,
                )?;
            }
            mir::BoolExpression::Coalesce { left, right } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterBoolCoalesce(*right));
                frame.tasks.push(EvaluationTask::NullableScalar(*left));
            }
            mir::BoolExpression::CollectionHas {
                collection,
                value,
                op,
            } => {
                let ownership = value.mixed_ownership();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionHas {
                    collection,
                    op,
                    ownership,
                });
                frame.tasks.push(EvaluationTask::Rvalue(*value));
            }
            mir::BoolExpression::CollectionIsEmpty { collection } => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::CollectionIsEmpty(collection));
            }
        }
        Ok(())
    }

    fn expand_string_expression(
        &mut self,
        expression: mir::StringExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::StringExpression::Literal(value)
            | mir::StringExpression::Constant { value, .. } => self.push_string(value)?,
            mir::StringExpression::Local(id) => {
                match read_local(&self.current_frame()?.locals, id)? {
                    LocalValue::String(value) => self.push_string(value.clone())?,
                    LocalValue::ByteRegion(_) => {
                        return Err(InterpreterError::new(
                            "MIR byte region was used as a string",
                        ));
                    }
                    LocalValue::Scalar(_) => {
                        return Err(InterpreterError::new(format!(
                            "MIR scalar local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::NullableString(_) => {
                        return Err(InterpreterError::new(format!(
                            "MIR nullable-string local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::Mixed(_) | LocalValue::NullableMixed(_) => {
                        return Err(InterpreterError::new(format!(
                            "MIR mixed local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::Error(_) | LocalValue::NullableError { .. } => {
                        return Err(InterpreterError::new(format!(
                            "MIR Error local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::Class { .. } => {
                        return Err(InterpreterError::new(format!(
                            "MIR class local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::NullableScalar { .. } | LocalValue::NullableClass { .. } => {
                        return Err(InterpreterError::new(format!(
                            "MIR nullable local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::SharedReference { .. }
                    | LocalValue::WeakReference { .. }
                    | LocalValue::NullableSharedReference { .. }
                    | LocalValue::NullableWeakReference { .. }
                    | LocalValue::WritableSharedReference { .. }
                    | LocalValue::WritableWeakReference { .. }
                    | LocalValue::NullableWritableSharedReference { .. }
                    | LocalValue::NullableWritableWeakReference { .. }
                    | LocalValue::SharedReferenceAccess { .. }
                    | LocalValue::NullableSharedReferenceAccess { .. } => {
                        return Err(InterpreterError::new(format!(
                            "MIR shared handle local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::Collection(_) => {
                        return Err(InterpreterError::new(format!(
                            "MIR collection local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::ForeignAggregate(_)
                    | LocalValue::NullableForeignAggregate { .. } => {
                        return Err(InterpreterError::new(
                            "MIR foreign aggregate local was used as another value type",
                        ));
                    }
                    LocalValue::PayloadEnum(_) | LocalValue::NullablePayloadEnum { .. } => {
                        return Err(InterpreterError::new(format!(
                            "MIR payload enum local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::Function(_) | LocalValue::NullableFunction { .. } => {
                        return Err(InterpreterError::new(format!(
                            "MIR function local local{} was used as a string value",
                            id.0
                        )));
                    }
                    LocalValue::ClosureEnvironment(_) => {
                        return Err(InterpreterError::new(format!(
                            "MIR closure environment local local{} was used as a string value",
                            id.0
                        )));
                    }
                }
            }
            mir::StringExpression::Static(id) => match self.statics.get(id.0) {
                Some(LocalValue::String(value)) => self.push_string(value.clone())?,
                _ => {
                    return Err(InterpreterError::new(format!(
                        "MIR static{} was used as string",
                        id.0
                    )));
                }
            },
            mir::StringExpression::MixedPayload(local) => {
                let value =
                    mixed_value_from_local(read_local(&self.current_frame()?.locals, local)?)
                        .ok_or_else(|| {
                            InterpreterError::new(
                                "MIR mixed string payload references another local type",
                            )
                        })?;
                let MixedValue::String(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR mixed string payload observed another tag",
                    ));
                };
                self.push_string(value.clone())?;
            }
            mir::StringExpression::NullableLocalAssumeNonNull(id) => {
                match read_local(&self.current_frame()?.locals, id)? {
                    LocalValue::NullableString(Some(value)) => self.push_string(value.clone())?,
                    LocalValue::NullableString(None) => {
                        return Err(InterpreterError::new(
                            "MIR nonnull string expression observed null",
                        ));
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR nonnull string expression references another local type",
                        ));
                    }
                }
            }
            mir::StringExpression::Property { object, property } => {
                match self.read_property(object, property)? {
                    LocalValue::String(value) => self.push_string(value)?,
                    _ => {
                        return Err(InterpreterError::new(format!(
                            "MIR property{} was used as a string value",
                            property.index
                        )));
                    }
                }
            }
            mir::StringExpression::ErrorMessage(error) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ErrorMessage);
                frame
                    .tasks
                    .push(EvaluationTask::Error(mir::InterfaceExpression {
                        interface: mir::InterfaceTypeId::ERROR,
                        value: *error,
                    }));
            }
            mir::StringExpression::Concat(parts) => {
                let count = parts.len();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::StringConcat(count));
                for part in parts.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::String(part));
                }
            }
            mir::StringExpression::Display(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::StringDisplay);
                frame.tasks.push(EvaluationTask::Value(value));
            }
            mir::StringExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::String),
                    span,
                )?;
            }
            mir::StringExpression::Format(format) => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::Format(*format));
            }
            mir::StringExpression::Coalesce { left, right } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterStringCoalesce(*right));
                frame.tasks.push(EvaluationTask::NullableString(*left));
            }
            mir::StringExpression::CollectionIndex {
                index_span,
                positional,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    positional,
                    collection,
                    index_span,
                    transfer: remove,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::StringExpression::CollectionKeyAt {
                collection,
                offset,
                index_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::CollectionKeyString(collection));
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*offset));
            }
            mir::StringExpression::Intrinsic(call) => {
                self.queue_string_intrinsic(*call)?;
            }
            mir::StringExpression::EnumBacking { enum_id, value } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::EnumBackingString(enum_id));
                frame.tasks.push(EvaluationTask::Enum(*value));
            }
        }
        Ok(())
    }

    fn expand_nullable_scalar_expression(
        &mut self,
        expression: mir::NullableScalarExpression,
    ) -> Result<(), InterpreterError> {
        let ty = expression.ty();
        match expression {
            mir::NullableScalarExpression::Null(_) => self.push_nullable_scalar(ty, None)?,
            mir::NullableScalarExpression::InlineClaim { ty, value, mode } => {
                let local = match value.as_ref() {
                    mir::NullableScalarExpression::Local { local, .. } => Some(*local),
                    _ => None,
                };
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::Inline(inline_value::Task::NullableClaim {
                        ty,
                        mode,
                        local,
                    }));
                frame.tasks.push(EvaluationTask::NullableScalar(*value));
            }
            mir::NullableScalarExpression::TransferGroupKey { group, key } => {
                let value = self.observed_transfer_key(group, key)?;
                self.push_nullable_scalar(ty, value)?;
            }
            mir::NullableScalarExpression::Value(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableScalarSome(ty));
                frame.tasks.push(EvaluationTask::Value(value));
            }
            mir::NullableScalarExpression::Local { local, .. } => {
                let LocalValue::NullableScalar { ty: actual, value } =
                    read_local(&self.current_frame()?.locals, local)?.clone()
                else {
                    return Err(InterpreterError::new(
                        "nullable scalar references another local type",
                    ));
                };
                if actual != ty {
                    return Err(InterpreterError::new(
                        "nullable scalar local changed type identity",
                    ));
                }
                self.push_nullable_scalar(ty, value)?;
            }
            mir::NullableScalarExpression::Property {
                object, property, ..
            } => {
                let LocalValue::NullableScalar { ty: actual, value } =
                    self.read_property(object, property)?
                else {
                    return Err(InterpreterError::new(
                        "nullable scalar property has another type",
                    ));
                };
                if actual != ty {
                    return Err(InterpreterError::new(
                        "nullable scalar property changed type identity",
                    ));
                }
                self.push_nullable_scalar(ty, value)?;
            }
            mir::NullableScalarExpression::Static { id, .. } => {
                let Some(LocalValue::NullableScalar { ty: actual, value }) =
                    self.statics.get(id.0).cloned()
                else {
                    return Err(InterpreterError::new(
                        "nullable scalar static has another type",
                    ));
                };
                if actual != ty {
                    return Err(InterpreterError::new(
                        "nullable scalar static changed type identity",
                    ));
                }
                self.push_nullable_scalar(ty, value)?;
            }
            mir::NullableScalarExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::NullableScalar(ty)),
                    span,
                )?;
            }
            mir::NullableScalarExpression::EnumBacking { enum_id, value } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableEnumBackingInt(enum_id));
                frame.tasks.push(EvaluationTask::NullableScalar(*value));
            }
            mir::NullableScalarExpression::StringIntrinsic(call) => {
                self.queue_string_intrinsic(*call)?;
            }
            mir::NullableScalarExpression::NullSafeProperty {
                object, property, ..
            } => {
                let owned_receiver = object.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterNullSafeProperty {
                    property,
                    result: mir::Type::NullableScalar(ty),
                    owned_receiver,
                });
                frame.tasks.push(EvaluationTask::NullableClass(*object));
            }
            mir::NullableScalarExpression::NullSafeCall {
                object,
                function,
                args,
                span,
                ..
            } => {
                let owned_receiver = object.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterNullSafeCall {
                    function,
                    args,
                    result: mir::Type::NullableScalar(ty),
                    owned_receiver,
                    call_site: span,
                });
                frame.tasks.push(EvaluationTask::NullableClass(*object));
            }
            mir::NullableScalarExpression::Coalesce { left, right, .. } => {
                if left.ty() != ty || right.ty() != ty {
                    return Err(InterpreterError::new(
                        "MIR nullable scalar coalesce operands changed type identity",
                    ));
                }
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullableScalarCoalesce(*right));
                frame.tasks.push(EvaluationTask::NullableScalar(*left));
            }
            mir::NullableScalarExpression::DictionaryGet {
                index_span,
                ty,
                collection,
                key,
                access,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: mir::Type::Scalar(ty),
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableScalarExpression::CollectionIndexOf { collection, value } => {
                let ownership = value.mixed_ownership();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionIndexOf {
                    collection,
                    ownership,
                });
                frame.tasks.push(EvaluationTask::Rvalue(*value));
            }
            mir::NullableScalarExpression::Parse { ty, value } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ParseNullableScalar(ty));
                frame.tasks.push(EvaluationTask::String(*value));
            }
            mir::NullableScalarExpression::TryConvert { ty, value, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::IntegerTryConvert(ty));
                frame.tasks.push(EvaluationTask::Integer(*value));
            }
        }
        Ok(())
    }

    fn expand_mixed_expression(
        &mut self,
        expression: mir::MixedExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::MixedExpression::Null => self.push_mixed(MixedValue::Null)?,
            mir::MixedExpression::Local { local, transfer } => {
                let value = if transfer {
                    self.current_frame_mut()?
                        .locals
                        .get_mut(local.0)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            InterpreterError::new(format!(
                                "MIR mixed local local{} was moved before use",
                                local.0
                            ))
                        })?
                } else {
                    read_local(&self.current_frame()?.locals, local)?.clone()
                };
                let value = mixed_value_from_local(&value)
                    .ok_or_else(|| {
                        InterpreterError::new("MIR mixed expression used another local type")
                    })?
                    .clone();
                self.push_mixed(value)?;
            }
            mir::MixedExpression::Property { object, property } => {
                let LocalValue::Mixed(value) = self.read_property(object, property)? else {
                    return Err(InterpreterError::new(
                        "MIR mixed property contains another value type",
                    ));
                };
                self.push_mixed(value)?;
            }
            mir::MixedExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::Mixed),
                    span,
                )?;
            }
            mir::MixedExpression::BoxValue { value, tag } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildMixedValue(tag));
                frame.tasks.push(EvaluationTask::Value(value));
            }
            mir::MixedExpression::BoxForeignAggregate(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ForeignAggregate(
                    foreign_aggregate::Task::Box,
                ));
                frame.tasks.push(EvaluationTask::ForeignAggregate(
                    foreign_aggregate::Task::Value(value),
                ));
            }
            mir::MixedExpression::BoxString { value, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildMixedString);
                frame.tasks.push(EvaluationTask::String(value));
            }
            mir::MixedExpression::BoxClass {
                value,
                payload_owned,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildMixedClass(payload_owned));
                frame.tasks.push(EvaluationTask::Class(value));
            }
            mir::MixedExpression::BoxPayloadEnum { value } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildMixedPayloadEnum);
                frame.tasks.push(EvaluationTask::PayloadEnum(*value));
            }
            mir::MixedExpression::BoxInterface {
                value,
                payload_owned,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildMixedInterface {
                    interface: value.interface,
                    payload_owned,
                });
                frame.tasks.push(EvaluationTask::Error(*value));
            }
            mir::MixedExpression::BoxFunction {
                value,
                payload_owned,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildMixedFunction(payload_owned));
                frame.tasks.push(EvaluationTask::Function(*value));
            }
            mir::MixedExpression::CollectionIndex {
                index_span,
                positional,
                collection,
                index,
                transfer,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                // An owning index read clones the box into an owned handle that shares the
                // collection element's payload owner; `removeAt` instead moves the element
                // out, so the popped box is already owned and must not be cloned.
                if transfer && !remove {
                    frame.tasks.push(EvaluationTask::OwnMixed);
                }
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    positional,
                    collection,
                    index_span,
                    transfer: remove,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_error_expression(
        &mut self,
        mir::InterfaceExpression {
            interface,
            value: expression,
        }: mir::InterfaceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::InterfaceValue::FromValue { value, vtable } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildValueInterface(vtable));
                frame.tasks.push(EvaluationTask::Rvalue(*value));
            }
            mir::InterfaceValue::NewCollectionIterator { source, vtable } => {
                let source = self.collection_local(source)?.clone().assume_non_null()?;
                let object = self.next_object;
                self.next_object += 1;
                self.collection_iterators.insert(object, (source, 0));
                self.push_error(InterfaceCarrier { object, vtable })?;
            }
            mir::InterfaceValue::SharedPayload { local } => {
                let value = self.shared_interface_payload(local)?.ok_or_else(|| {
                    InterpreterError::new("non-null shared interface projection is absent")
                })?;
                self.push_local_value(LocalValue::Error(value))?;
            }
            mir::InterfaceValue::NarrowedLocal {
                local,
                interface,
                transfer,
            } => {
                let parts = self.nominal_local_parts(local, transfer)?;
                if self.pending_panic.is_some() {
                    return Ok(());
                }
                let (object, implementing) =
                    parts.ok_or_else(|| InterpreterError::new("narrowed interface is null"))?;
                let vtable = self
                    .program
                    .interface_vtable(implementing, interface)
                    .ok_or_else(|| {
                        InterpreterError::new("narrowed interface has no matching view")
                    })?;
                self.push_error(InterfaceCarrier { object, vtable })?;
            }
            mir::InterfaceValue::Upcast { source, interface } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ConvertInterfaceView {
                    interface,
                    nullable: false,
                });
                frame.tasks.push(EvaluationTask::Error(*source));
            }
            mir::InterfaceValue::Local { local, transfer } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::Error(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR error expression used another local type",
                    ));
                };
                self.push_error(value)?;
            }
            mir::InterfaceValue::NullableLocalAssumeNonNull { local, transfer } => {
                let value = if transfer {
                    self.current_frame_mut()?
                        .locals
                        .get_mut(local.0)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            InterpreterError::new(format!(
                                "MIR nullable error local local{} was moved before use",
                                local.0
                            ))
                        })?
                } else {
                    read_local(&self.current_frame()?.locals, local)?.clone()
                };
                let LocalValue::NullableError {
                    value: Some(value), ..
                } = value
                else {
                    return Err(InterpreterError::new(
                        "MIR nonnull Error expression used an absent or incompatible local",
                    ));
                };
                self.push_error(value)?;
            }
            mir::InterfaceValue::FromClass { object, vtable } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildInterface(vtable));
                frame.tasks.push(EvaluationTask::Class(*object));
            }
            mir::InterfaceValue::FromNullableClass { object, vtable } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildInterface(vtable));
                frame.tasks.push(EvaluationTask::NullableClass(*object));
            }
            mir::InterfaceValue::Property {
                object,
                property,
                transfer,
            } => {
                let value = if transfer {
                    self.take_property(object, property)?
                } else {
                    self.read_property(object, property)?
                };
                let LocalValue::Error(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR error property contains another value type",
                    ));
                };
                self.push_error(value)?;
            }
            mir::InterfaceValue::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::Interface(interface)),
                    span,
                )?;
            }
            mir::InterfaceValue::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    collection,
                    index_span,
                    transfer: remove,
                    positional,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_nullable_error_expression(
        &mut self,
        mir::NullableInterfaceExpression {
            interface,
            value: expression,
        }: mir::NullableInterfaceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableInterfaceValue::SharedPayload { local } => {
                let value = self.shared_interface_payload(local)?;
                self.push_nullable_error(interface, value)?;
            }
            mir::NullableInterfaceValue::Upcast { source, interface } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ConvertInterfaceView {
                    interface,
                    nullable: true,
                });
                frame.tasks.push(EvaluationTask::NullableError(*source));
            }
            mir::NullableInterfaceValue::Null => self.push_nullable_error(interface, None)?,
            mir::NullableInterfaceValue::Present(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableErrorSome(interface));
                frame
                    .tasks
                    .push(EvaluationTask::Error(mir::InterfaceExpression {
                        interface,
                        value,
                    }));
            }
            mir::NullableInterfaceValue::Local { local, transfer } => {
                let value = if transfer {
                    self.current_frame_mut()?
                        .locals
                        .get_mut(local.0)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            InterpreterError::new(format!(
                                "MIR nullable error local local{} was moved before use",
                                local.0
                            ))
                        })?
                } else {
                    read_local(&self.current_frame()?.locals, local)?.clone()
                };
                let LocalValue::NullableError { value, .. } = value else {
                    return Err(InterpreterError::new(
                        "MIR nullable error expression used another local type",
                    ));
                };
                self.push_nullable_error(interface, value)?;
            }
            mir::NullableInterfaceValue::Property {
                object,
                property,
                transfer,
            } => {
                let value = if transfer {
                    self.take_property(object, property)?
                } else {
                    self.read_property(object, property)?
                };
                let LocalValue::NullableError { value, .. } = value else {
                    return Err(InterpreterError::new(
                        "MIR nullable error property contains another value type",
                    ));
                };
                self.push_nullable_error(interface, value)?;
            }
            mir::NullableInterfaceValue::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::NullableInterface(interface)),
                    span,
                )?;
            }
            mir::NullableInterfaceValue::DictionaryGet {
                index_span,
                collection,
                key,
                access,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: mir::Type::Interface(interface),
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableInterfaceValue::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    collection,
                    index_span,
                    transfer: remove,
                    positional,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_nullable_mixed_expression(
        &mut self,
        expression: mir::NullableMixedExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableMixedExpression::Null => self.push_nullable_mixed(None)?,
            mir::NullableMixedExpression::Mixed(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildNullableMixedSome);
                frame.tasks.push(EvaluationTask::Mixed(value));
            }
            mir::NullableMixedExpression::BoxNullablePayloadEnum(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableMixedPayloadEnum);
                frame
                    .tasks
                    .push(EvaluationTask::NullablePayloadEnum(*value));
            }
            mir::NullableMixedExpression::Local { local, transfer } => {
                let value = if transfer {
                    self.current_frame_mut()?
                        .locals
                        .get_mut(local.0)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            InterpreterError::new(format!(
                                "MIR nullable mixed local local{} was moved before use",
                                local.0
                            ))
                        })?
                } else {
                    read_local(&self.current_frame()?.locals, local)?.clone()
                };
                let LocalValue::NullableMixed(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR nullable mixed expression used another local type",
                    ));
                };
                self.push_nullable_mixed(value)?;
            }
            mir::NullableMixedExpression::Property { object, property } => {
                let LocalValue::NullableMixed(value) = self.read_property(object, property)? else {
                    return Err(InterpreterError::new(
                        "MIR nullable mixed property contains another value type",
                    ));
                };
                self.push_nullable_mixed(value)?;
            }
            mir::NullableMixedExpression::CollectionGet {
                collection,
                key,
                index_span,
                access,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: mir::Type::Mixed,
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableMixedExpression::CollectionIndex {
                collection,
                index,
                index_span,
                positional,
                transfer,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                if transfer && !remove {
                    frame
                        .tasks
                        .push(EvaluationTask::OwnNullableMixed(mir::MixedOwnership::None));
                }
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    collection,
                    index_span,
                    transfer: remove,
                    positional,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::NullableMixedExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::NullableMixed),
                    span,
                )?;
            }
            mir::NullableMixedExpression::Coalesce {
                left,
                right,
                transfer: _,
            } => {
                let left_ownership = left.ownership();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullableMixedCoalesce {
                        right: *right,
                        left_ownership,
                    });
                frame.tasks.push(EvaluationTask::NullableMixed(*left));
            }
        }
        Ok(())
    }

    fn expand_nullable_string_expression(
        &mut self,
        expression: mir::NullableStringExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableStringExpression::Null => self.push_nullable_string(None)?,
            mir::NullableStringExpression::String(value) => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildNullableSome);
                frame.tasks.push(EvaluationTask::String(value));
            }
            mir::NullableStringExpression::Local(local) => {
                match read_local(&self.current_frame()?.locals, local)? {
                    LocalValue::NullableString(value) => {
                        self.push_nullable_string(value.clone())?;
                    }
                    _ => {
                        return Err(InterpreterError::new(format!(
                            "MIR non-nullable local local{} used as ?string",
                            local.0
                        )));
                    }
                }
            }
            mir::NullableStringExpression::Static(id) => match self.statics.get(id.0) {
                Some(LocalValue::NullableString(value)) => {
                    self.push_nullable_string(value.clone())?;
                }
                _ => {
                    return Err(InterpreterError::new(format!(
                        "MIR static{} was used as ?string",
                        id.0
                    )));
                }
            },
            mir::NullableStringExpression::Property { object, property } => {
                match self.read_property(object, property)? {
                    LocalValue::NullableString(value) => self.push_nullable_string(value)?,
                    _ => {
                        return Err(InterpreterError::new(format!(
                            "MIR property{} was used as a nullable string value",
                            property.index
                        )));
                    }
                }
            }
            mir::NullableStringExpression::ReadLine {
                prompt,
                prompt_span,
            } => {
                // The prompt evaluates first and exactly once; the continuation then
                // writes it, flushes, and reads one line.
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ReadLine(prompt_span));
                frame.tasks.push(EvaluationTask::String(*prompt));
            }
            mir::NullableStringExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::NullableString),
                    span,
                )?;
            }
            mir::NullableStringExpression::EnumBacking { enum_id, value } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::NullableEnumBackingString(enum_id));
                frame.tasks.push(EvaluationTask::NullableScalar(*value));
            }
            mir::NullableStringExpression::Intrinsic(call) => {
                self.queue_string_intrinsic(*call)?;
            }
            mir::NullableStringExpression::NullSafeProperty { object, property } => {
                let owned_receiver = object.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterNullSafeProperty {
                    property,
                    result: mir::Type::NullableString,
                    owned_receiver,
                });
                frame.tasks.push(EvaluationTask::NullableClass(*object));
            }
            mir::NullableStringExpression::NullSafeCall {
                object,
                function,
                args,
                span,
                ..
            } => {
                let owned_receiver = object.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterNullSafeCall {
                    function,
                    args,
                    result: mir::Type::NullableString,
                    owned_receiver,
                    call_site: span,
                });
                frame.tasks.push(EvaluationTask::NullableClass(*object));
            }
            mir::NullableStringExpression::Coalesce { left, right } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullableStringCoalesce(*right));
                frame.tasks.push(EvaluationTask::NullableString(*left));
            }
            mir::NullableStringExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: mir::Type::String,
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
        }
        Ok(())
    }

    fn expand_function_expression(
        &mut self,
        expression: mir::FunctionExpression,
    ) -> Result<(), InterpreterError> {
        let function_type = expression.function_type();
        match expression {
            mir::FunctionExpression::Create {
                descriptor,
                captures,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishClosureCreate {
                    function_type,
                    descriptor,
                    captures: captures.clone(),
                });
                for capture in captures.into_iter().rev() {
                    if let mir::ClosureCaptureOperand::CopyValue(value)
                    | mir::ClosureCaptureOperand::MoveValue(value) = capture
                    {
                        frame.tasks.push(EvaluationTask::Rvalue(value));
                    }
                }
            }
            mir::FunctionExpression::Local {
                local, transfer, ..
            } => {
                let mut value = self.read_or_take_local(local, transfer)?;
                let LocalValue::Function(function) = &mut value else {
                    return Err(InterpreterError::new(
                        "function expression read another local type",
                    ));
                };
                if function.function_type != function_type {
                    return Err(InterpreterError::new(
                        "function expression changed structural type",
                    ));
                }
                if !transfer {
                    function.owns_environment = false;
                }
                self.push_local_value(value)?;
            }
            mir::FunctionExpression::Property {
                object, property, ..
            } => {
                let mut value = self.read_property(object, property)?;
                let LocalValue::Function(function) = &mut value else {
                    return Err(InterpreterError::new(
                        "function property read another value type",
                    ));
                };
                function.owns_environment = false;
                self.push_local_value(value)?;
            }
            mir::FunctionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::Function(function_type)),
                span,
            )?,
            mir::FunctionExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    collection,
                    index_span,
                    transfer: remove,
                    positional,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::FunctionExpression::MixedPayload {
                mixed, transfer, ..
            } => {
                let value = if transfer {
                    self.current_frame_mut()?
                        .locals
                        .get_mut(mixed.0)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            InterpreterError::new("mixed function payload was moved before use")
                        })?
                } else {
                    read_local(&self.current_frame()?.locals, mixed)?.clone()
                };
                let mixed = mixed_value_from_local(&value).ok_or_else(|| {
                    InterpreterError::new("mixed function payload references another local type")
                })?;
                let MixedValue::Function {
                    value,
                    owner,
                    payload_owned,
                } = mixed
                else {
                    return Err(InterpreterError::new(
                        "mixed function payload observed another tag",
                    ));
                };
                if value.function_type != function_type {
                    return Err(InterpreterError::new(
                        "mixed function payload observed another structural type",
                    ));
                }
                let mut value = value.clone();
                if transfer {
                    let claims = owner.get();
                    let owns_final = claims != 0 && claims == 1 && *payload_owned;
                    if claims != 0 {
                        owner.set(claims - 1);
                    }
                    if !owns_final {
                        self.pending_panic = Some("P1321");
                        return Ok(());
                    }
                } else {
                    value.owns_environment = false;
                }
                self.push_local_value(LocalValue::Function(value))?;
            }
            mir::FunctionExpression::AssumePresent { value, .. } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AssumeNullableFunctionPresent(function_type));
                frame.tasks.push(EvaluationTask::NullableFunction(*value));
            }
        }
        Ok(())
    }

    fn expand_nullable_function_expression(
        &mut self,
        expression: mir::NullableFunctionExpression,
    ) -> Result<(), InterpreterError> {
        let function_type = expression.function_type();
        match expression {
            mir::NullableFunctionExpression::Null { .. } => {
                self.push_local_value(LocalValue::NullableFunction {
                    function_type,
                    value: None,
                })?;
            }
            mir::NullableFunctionExpression::Present(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableFunctionSome(function_type));
                frame.tasks.push(EvaluationTask::Function(value));
            }
            mir::NullableFunctionExpression::Local {
                local, transfer, ..
            } => {
                let mut value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableFunction {
                    function_type: actual,
                    value: function,
                } = &mut value
                else {
                    return Err(InterpreterError::new(
                        "nullable function expression read another local type",
                    ));
                };
                if *actual != function_type {
                    return Err(InterpreterError::new(
                        "nullable function expression changed structural type",
                    ));
                }
                if !transfer {
                    if let Some(function) = function {
                        function.owns_environment = false;
                    }
                }
                self.push_local_value(value)?;
            }
            mir::NullableFunctionExpression::Property {
                object, property, ..
            } => {
                let mut value = self.read_property(object, property)?;
                let LocalValue::NullableFunction {
                    value: function, ..
                } = &mut value
                else {
                    return Err(InterpreterError::new(
                        "nullable function property read another value type",
                    ));
                };
                if let Some(function) = function {
                    function.owns_environment = false;
                }
                self.push_local_value(value)?;
            }
            mir::NullableFunctionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::NullableFunction(function_type)),
                span,
            )?,
            mir::NullableFunctionExpression::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: mir::Type::Function(function_type),
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableFunctionExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    collection,
                    index_span,
                    transfer: remove,
                    positional,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn finish_closure_create(
        &mut self,
        function_type: mir::FunctionTypeId,
        descriptor: mir::ClosureDescriptorId,
        captures: Vec<mir::ClosureCaptureOperand>,
    ) -> Result<(), InterpreterError> {
        let descriptor_definition = self
            .program
            .closure_descriptors
            .get(descriptor.0)
            .filter(|candidate| candidate.id == descriptor)
            .ok_or_else(|| InterpreterError::new("closure descriptor does not exist"))?;
        if descriptor_definition.function_type != function_type {
            return Err(InterpreterError::new(
                "closure descriptor changed structural function type",
            ));
        }
        let owned_count = captures
            .iter()
            .filter(|capture| {
                matches!(
                    capture,
                    mir::ClosureCaptureOperand::CopyValue(_)
                        | mir::ClosureCaptureOperand::MoveValue(_)
                )
            })
            .count();
        let mut owned_values = self.take_call_arguments(owned_count)?.into_iter();
        let environment = match descriptor_definition.environment_layout {
            None => None,
            Some(layout_id) => {
                let layout = self
                    .program
                    .closure_environment_layouts
                    .get(layout_id.0)
                    .filter(|candidate| candidate.id == layout_id)
                    .ok_or_else(|| {
                        InterpreterError::new("closure environment layout is missing")
                    })?;
                let mut fields = Vec::with_capacity(layout.fields.len());
                for (capture, _) in captures.into_iter().zip(&layout.fields) {
                    let value = match capture {
                        mir::ClosureCaptureOperand::BorrowLocal { local, writable } => {
                            ClosureEnvironmentFieldValue::Borrowed {
                                place: self.place_for_local(local)?,
                                writable,
                            }
                        }
                        mir::ClosureCaptureOperand::CopyValue(_)
                        | mir::ClosureCaptureOperand::MoveValue(_) => {
                            ClosureEnvironmentFieldValue::Owned(Some(
                                owned_values.next().ok_or_else(|| {
                                    InterpreterError::new(
                                        "closure capture evaluation produced too few values",
                                    )
                                })?,
                            ))
                        }
                    };
                    fields.push(value);
                }
                let handle = ClosureEnvironmentHandle {
                    id: self.next_closure_environment,
                    layout: layout_id,
                };
                self.next_closure_environment = self
                    .next_closure_environment
                    .checked_add(1)
                    .ok_or_else(|| {
                        InterpreterError::new("closure environment identity overflow")
                    })?;
                self.closure_environment_allocations = self
                    .closure_environment_allocations
                    .checked_add(1)
                    .ok_or_else(|| {
                        InterpreterError::new("closure environment allocation count overflow")
                    })?;
                self.closure_environments.insert(
                    handle,
                    ClosureEnvironmentValue {
                        layout: layout_id,
                        fields,
                        released: false,
                    },
                );
                Some(handle)
            }
        };
        self.push_local_value(LocalValue::Function(FunctionValue {
            function_type,
            descriptor,
            owns_environment: environment.is_some(),
            environment,
        }))
    }

    fn expand_class_expression(
        &mut self,
        expression: mir::ClassExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::ClassExpression::Upcast { value, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::Class(*value));
            }
            mir::ClassExpression::InterfacePayload {
                class,
                local,
                transfer,
            } => {
                let (object, actual) = self
                    .nominal_local_parts(local, transfer)?
                    .ok_or_else(|| InterpreterError::new("narrowed class is null"))?;
                let mir::ImplementingType::Class(actual) = actual else {
                    return Err(InterpreterError::new(
                        "narrowed class payload is a collection",
                    ));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "narrowed interface payload has another class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class { object, class });
            }
            mir::ClassExpression::InterfaceReceiver {
                class,
                receiver,
                vtable,
                transfer,
            } => {
                let LocalValue::Error(value) = self.read_or_take_local(receiver, transfer)? else {
                    return Err(InterpreterError::new(
                        "interface entry receiver is not a carrier",
                    ));
                };
                if value.vtable != vtable || self.interface_class(value)? != class {
                    return Err(InterpreterError::new(
                        "interface entry received an incompatible dynamic payload",
                    ));
                }
                let object = value.object;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class { object, class });
            }
            mir::ClassExpression::Local {
                class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::Class {
                    object,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(format!(
                        "MIR class expression expected class#{}, got {}",
                        class.0,
                        local_value_type(self.program, &value)
                    )));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(format!(
                        "MIR class expression cannot upcast class#{} to class#{}",
                        actual.0, class.0
                    )));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class {
                        object,
                        class: actual,
                    });
            }
            mir::ClassExpression::FileReadinessSource { class, file } => {
                let LocalValue::Class { object, .. } =
                    read_local(&self.current_frame()?.locals, file)?
                else {
                    return Err(InterpreterError::new("readiness source has no file owner"));
                };
                let object = *object;
                let source = readiness_set::Source::File(object);
                let values = &mut self.current_frame_mut()?.values;
                values.push(EvaluationValue::Class { object, class });
                values.set_place(Some(InterpreterPlace {
                    storage: InterpreterPlaceStorage::ReadinessSource { source, class },
                    ty: mir::Type::Class(class),
                    payload_projection: None,
                }));
            }
            mir::ClassExpression::StandardReadinessSource { class, stream, .. } => {
                let source = readiness_set::Source::Standard(stream);
                let object = self.readiness_source_home(source);
                let values = &mut self.current_frame_mut()?.values;
                values.push(EvaluationValue::Class { object, class });
                values.set_place(Some(InterpreterPlace {
                    storage: InterpreterPlaceStorage::ReadinessSource { source, class },
                    ty: mir::Type::Class(class),
                    payload_projection: None,
                }));
            }
            mir::ClassExpression::Property {
                class,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::Class {
                    object,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(format!(
                        "MIR property{} was used as a class value",
                        property.index
                    )));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(format!(
                        "MIR class property produced class#{}, expected class#{}",
                        actual.0, class.0
                    )));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class {
                        object,
                        class: actual,
                    });
            }
            mir::ClassExpression::Call {
                class,
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::Class(class)),
                    span,
                )?;
            }
            mir::ClassExpression::New {
                class: _,
                concrete_class,
                properties,
                constructor,
                args,
                span,
            } => {
                let temporary_arg_drops = if let Some(constructor) = constructor {
                    let definition = function_in(self.program, constructor)?;
                    temporary_argument_drop_order(&args, definition, 1, |index| {
                        properties.iter().any(|property| {
                            matches!(
                                property.source,
                                mir::PropertyValueSource::ConstructorArgument(argument)
                                    if argument == index
                            )
                        })
                    })?
                } else {
                    Vec::new()
                };
                let argument_places = if let Some(constructor) = constructor {
                    self.direct_call_argument_places(
                        function_in(self.program, constructor)?,
                        &args,
                        1,
                    )?
                } else {
                    Vec::new()
                };
                let property_expression_count = properties
                    .iter()
                    .filter(|property| {
                        matches!(property.source, mir::PropertyValueSource::Expression(_))
                    })
                    .count();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildClassNew {
                    class: concrete_class,
                    properties: properties.clone(),
                    constructor,
                    argument_count: args.len(),
                    argument_places,
                    property_expression_count,
                    temporary_arg_drops,
                    checked: None,
                    call_site: span,
                });
                for argument in args.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::Rvalue(argument));
                }
                for property in properties.into_iter().rev() {
                    if let mir::PropertyValueSource::Expression(value) = property.source {
                        frame.tasks.push(EvaluationTask::Rvalue(value));
                    }
                }
            }
            mir::ClassExpression::NullableLocalAssumeNonNull {
                class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableClass {
                    object: Some(object),
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nonnull class expression observed null",
                    ));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "nonnull class expression has another class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class {
                        object,
                        class: actual,
                    });
            }
            mir::ClassExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary_class().is_some();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterClassCoalesce {
                    right: *right,
                    left_owned,
                    transfer,
                });
                frame.tasks.push(EvaluationTask::NullableClass(*left));
            }
            mir::ClassExpression::CollectionIndex {
                index_span,
                positional,
                class,
                collection,
                index,
                transfer,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionIndexClass {
                    positional,
                    collection,
                    class,
                    transfer,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::ClassExpression::MixedPayload {
                class,
                mixed,
                transfer,
            } => {
                let parts = self.nominal_local_parts(mixed, transfer)?;
                if self.pending_panic.is_some() {
                    return Ok(());
                }
                let (object, actual) =
                    parts.ok_or_else(|| InterpreterError::new("mixed payload is not nominal"))?;
                let mir::ImplementingType::Class(actual) = actual else {
                    return Err(InterpreterError::new("mixed class payload is a collection"));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "MIR mixed class payload observed another class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class {
                        object,
                        class: actual,
                    });
            }
            mir::ClassExpression::SharedPayload { class, reference } => {
                let drop_receiver = reference.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishSharedPayload(class, drop_receiver));
                frame
                    .tasks
                    .push(EvaluationTask::SharedReference(*reference));
            }
            mir::ClassExpression::SharedAccessPayload { class, access, .. } => {
                let value = self.shared_access_payload(access)?;
                let LocalValue::Class {
                    object,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "MIR shared access payload is not a class",
                    ));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "MIR shared access payload has another class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Class {
                        object,
                        class: actual,
                    });
            }
        }
        Ok(())
    }

    fn expand_shared_reference_expression(
        &mut self,
        expression: mir::SharedReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::SharedReferenceExpression::New {
                payload: class,
                value,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildSharedReference(class));
                frame.tasks.push(EvaluationTask::Rvalue(*value));
            }
            mir::SharedReferenceExpression::Local {
                payload: class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::SharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "shared expression read another local type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "shared expression changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReference { control, class });
            }
            mir::SharedReferenceExpression::NullableLocalAssumeNonNull {
                payload: class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableSharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nonnull shared expression read another local type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nonnull shared expression changed payload class",
                    ));
                }
                let control = control.ok_or_else(|| {
                    InterpreterError::new("nonnull shared expression received null")
                })?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReference { control, class });
            }
            mir::SharedReferenceExpression::Property {
                payload: class,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::SharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "shared property read another value type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "shared property changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReference { control, class });
            }
            mir::SharedReferenceExpression::Call {
                payload: class,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::SharedReference(class)),
                span,
            )?,
            mir::SharedReferenceExpression::Share {
                payload: class,
                value,
            } => {
                let drop_receiver = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishSharedShare(class, drop_receiver));
                frame.tasks.push(EvaluationTask::SharedReference(*value));
            }
            mir::SharedReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterSharedCoalesce {
                    right: *right,
                    left_owned,
                    transfer,
                });
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReference(*left));
            }
            mir::SharedReferenceExpression::CollectionIndex {
                index_span,
                positional,
                payload: class,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionIndexShared {
                    positional,
                    collection,
                    class,
                    weak: false,
                    nullable: false,
                    transfer: remove,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_weak_reference_expression(
        &mut self,
        expression: mir::WeakReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::WeakReferenceExpression::Local {
                payload: class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::WeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "weak expression read another local type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "weak expression changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WeakReference { control, class });
            }
            mir::WeakReferenceExpression::NullableLocalAssumeNonNull {
                payload: class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableWeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nonnull weak expression read another local type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nonnull weak expression changed payload class",
                    ));
                }
                let control = control.ok_or_else(|| {
                    InterpreterError::new("nonnull weak expression received null")
                })?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WeakReference { control, class });
            }
            mir::WeakReferenceExpression::Property {
                payload: class,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::WeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "weak property read another value type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new("weak property changed payload class"));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WeakReference { control, class });
            }
            mir::WeakReferenceExpression::Call {
                payload: class,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::WeakReference(class)),
                span,
            )?,
            mir::WeakReferenceExpression::Create {
                payload: class,
                value,
            } => {
                let drop_receiver = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishWeakCreation(class, drop_receiver));
                frame.tasks.push(EvaluationTask::SharedReference(*value));
            }
            mir::WeakReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterWeakCoalesce {
                    right: *right,
                    left_owned,
                    transfer,
                });
                frame
                    .tasks
                    .push(EvaluationTask::NullableWeakReference(*left));
            }
            mir::WeakReferenceExpression::CollectionIndex {
                index_span,
                positional,
                payload: class,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionIndexShared {
                    positional,
                    collection,
                    class,
                    weak: true,
                    nullable: false,
                    transfer: remove,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_nullable_shared_reference_expression(
        &mut self,
        expression: mir::NullableSharedReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableSharedReferenceExpression::Null(class) => self
                .current_frame_mut()?
                .values
                .push(EvaluationValue::NullableSharedReference {
                    control: None,
                    class,
                }),
            mir::NullableSharedReferenceExpression::Shared(value) => {
                let class = value.payload();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableSharedSome(class));
                frame.tasks.push(EvaluationTask::SharedReference(value));
            }
            mir::NullableSharedReferenceExpression::Local {
                payload: class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableSharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable shared expression read another local type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nullable shared expression changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference { control, class });
            }
            mir::NullableSharedReferenceExpression::Property {
                payload: class,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::NullableSharedReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable shared property read another value type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nullable shared property changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference { control, class });
            }
            mir::NullableSharedReferenceExpression::Call {
                payload: class,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::NullableSharedReference(class)),
                span,
            )?,
            mir::NullableSharedReferenceExpression::Acquire {
                payload: class,
                value,
            } => {
                let drop_receiver = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishWeakAcquire(class, drop_receiver));
                frame.tasks.push(EvaluationTask::WeakReference(*value));
            }
            mir::NullableSharedReferenceExpression::NullSafeShare {
                payload: class,
                value,
            } => {
                let drop_receiver = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishNullSafeShare(class, drop_receiver));
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReference(*value));
            }
            mir::NullableSharedReferenceExpression::NullSafeAcquire {
                payload: class,
                value,
            } => {
                let drop_receiver = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishNullSafeWeakAcquire(
                    class,
                    drop_receiver,
                ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableWeakReference(*value));
            }
            mir::NullableSharedReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullableSharedCoalesce {
                        right: *right,
                        left_owned,
                        transfer,
                    });
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReference(*left));
            }
            mir::NullableSharedReferenceExpression::DictionaryGet {
                index_span,
                payload: class,
                collection,
                key,
                access,
                stored_nullable,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: if stored_nullable {
                        mir::Type::NullableSharedReference(class)
                    } else {
                        mir::Type::SharedReference(class)
                    },
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableSharedReferenceExpression::CollectionIndex {
                index_span,
                positional,
                payload: class,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionIndexShared {
                    positional,
                    collection,
                    class,
                    weak: false,
                    nullable: true,
                    transfer: remove,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_nullable_weak_reference_expression(
        &mut self,
        expression: mir::NullableWeakReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableWeakReferenceExpression::Null(class) => self
                .current_frame_mut()?
                .values
                .push(EvaluationValue::NullableWeakReference {
                    control: None,
                    class,
                }),
            mir::NullableWeakReferenceExpression::Weak(value) => {
                let class = value.payload();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableWeakSome(class));
                frame.tasks.push(EvaluationTask::WeakReference(value));
            }
            mir::NullableWeakReferenceExpression::Local {
                payload: class,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableWeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable weak expression read another local type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nullable weak expression changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWeakReference { control, class });
            }
            mir::NullableWeakReferenceExpression::Property {
                payload: class,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::NullableWeakReference {
                    control,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable weak property read another value type",
                    ));
                };
                if actual != class {
                    return Err(InterpreterError::new(
                        "nullable weak property changed payload class",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWeakReference { control, class });
            }
            mir::NullableWeakReferenceExpression::Call {
                payload: class,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::NullableWeakReference(class)),
                span,
            )?,
            mir::NullableWeakReferenceExpression::NullSafeCreate {
                payload: class,
                value,
            } => {
                let drop_receiver = value.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishNullSafeWeakCreation(
                    class,
                    drop_receiver,
                ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReference(*value));
            }
            mir::NullableWeakReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterNullableWeakCoalesce {
                    right: *right,
                    left_owned,
                    transfer,
                });
                frame
                    .tasks
                    .push(EvaluationTask::NullableWeakReference(*left));
            }
            mir::NullableWeakReferenceExpression::DictionaryGet {
                index_span,
                payload: class,
                collection,
                key,
                access,
                stored_nullable,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: if stored_nullable {
                        mir::Type::NullableWeakReference(class)
                    } else {
                        mir::Type::WeakReference(class)
                    },
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableWeakReferenceExpression::CollectionIndex {
                index_span,
                positional,
                payload: class,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::CollectionIndexShared {
                    positional,
                    collection,
                    class,
                    weak: true,
                    nullable: true,
                    transfer: remove,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_writable_shared_reference_expression(
        &mut self,
        expression: mir::WritableSharedReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::WritableSharedReferenceExpression::New { payload, value } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildWritableSharedReference(payload));
                frame.tasks.push(EvaluationTask::Rvalue(*value));
            }
            mir::WritableSharedReferenceExpression::Local {
                payload,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::WritableSharedReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "writable shared expression read another local type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "writable shared expression changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableSharedReference { control, payload });
            }
            mir::WritableSharedReferenceExpression::NullableLocalAssumeNonNull {
                payload,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableWritableSharedReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nonnull writable shared expression read another local type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nonnull writable shared expression changed payload type",
                    ));
                }
                let control = control.ok_or_else(|| {
                    InterpreterError::new("nonnull writable shared expression received null")
                })?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableSharedReference { control, payload });
            }
            mir::WritableSharedReferenceExpression::Property {
                payload,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::WritableSharedReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "writable shared property read another value type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "writable shared property changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableSharedReference { control, payload });
            }
            mir::WritableSharedReferenceExpression::Call {
                payload,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::WritableSharedReference(payload)),
                span,
            )?,
            mir::WritableSharedReferenceExpression::Share { payload, value } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishWritableSharedShare(
                    payload,
                    drop_receiver,
                ));
                frame
                    .tasks
                    .push(EvaluationTask::WritableSharedReference(*value));
            }
            mir::WritableSharedReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterWritableSharedCoalesce {
                        right: *right,
                        left_owned,
                        transfer,
                    });
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReference(*left));
            }
            mir::WritableSharedReferenceExpression::CollectionIndex {
                index_span,
                positional,
                payload,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::CollectionIndexWritableShared {
                        positional,
                        collection,
                        payload,
                        weak: false,
                        nullable: false,
                        transfer: remove,
                    });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_writable_weak_reference_expression(
        &mut self,
        expression: mir::WritableWeakReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::WritableWeakReferenceExpression::Local {
                payload,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::WritableWeakReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "writable weak expression read another local type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "writable weak expression changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableWeakReference { control, payload });
            }
            mir::WritableWeakReferenceExpression::NullableLocalAssumeNonNull {
                payload,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableWritableWeakReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nonnull writable weak expression read another local type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nonnull writable weak expression changed payload type",
                    ));
                }
                let control = control.ok_or_else(|| {
                    InterpreterError::new("nonnull writable weak expression received null")
                })?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableWeakReference { control, payload });
            }
            mir::WritableWeakReferenceExpression::Property {
                payload,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::WritableWeakReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "writable weak property read another value type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "writable weak property changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::WritableWeakReference { control, payload });
            }
            mir::WritableWeakReferenceExpression::Call {
                payload,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::WritableWeakReference(payload)),
                span,
            )?,
            mir::WritableWeakReferenceExpression::Create { payload, value } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishWritableWeakCreation(
                    payload,
                    drop_receiver,
                ));
                frame
                    .tasks
                    .push(EvaluationTask::WritableSharedReference(*value));
            }
            mir::WritableWeakReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterWritableWeakCoalesce {
                    right: *right,
                    left_owned,
                    transfer,
                });
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableWeakReference(*left));
            }
            mir::WritableWeakReferenceExpression::CollectionIndex {
                index_span,
                positional,
                payload,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::CollectionIndexWritableShared {
                        positional,
                        collection,
                        payload,
                        weak: true,
                        nullable: false,
                        transfer: remove,
                    });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
        }
        Ok(())
    }

    fn expand_nullable_writable_shared_reference_expression(
        &mut self,
        expression: mir::NullableWritableSharedReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableWritableSharedReferenceExpression::Null(payload) => {
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableSharedReference {
                        control: None,
                        payload,
                    },
                );
            }
            mir::NullableWritableSharedReferenceExpression::Strong(value) => {
                let payload = value.payload();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableWritableSharedSome(payload));
                frame
                    .tasks
                    .push(EvaluationTask::WritableSharedReference(value));
            }
            mir::NullableWritableSharedReferenceExpression::Local {
                payload,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableWritableSharedReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable writable shared expression read another local type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nullable writable shared expression changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableSharedReference { control, payload });
            }
            mir::NullableWritableSharedReferenceExpression::Property {
                payload,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::NullableWritableSharedReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable writable shared property read another value type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nullable writable shared property changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableSharedReference { control, payload });
            }
            mir::NullableWritableSharedReferenceExpression::Call {
                payload,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::NullableWritableSharedReference(payload)),
                span,
            )?,
            mir::NullableWritableSharedReferenceExpression::Acquire { payload, value } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishWritableWeakAcquire(
                    payload,
                    drop_receiver,
                ));
                frame
                    .tasks
                    .push(EvaluationTask::WritableWeakReference(*value));
            }
            mir::NullableWritableSharedReferenceExpression::NullSafeShare { payload, value } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishWritableNullSafeShare(
                        payload,
                        drop_receiver,
                    ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReference(*value));
            }
            mir::NullableWritableSharedReferenceExpression::NullSafeAcquire { payload, value } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishWritableNullSafeWeakAcquire(
                        payload,
                        drop_receiver,
                    ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableWeakReference(*value));
            }
            mir::NullableWritableSharedReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullableWritableSharedCoalesce {
                        right: *right,
                        left_owned,
                        transfer,
                    });
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReference(*left));
            }
            mir::NullableWritableSharedReferenceExpression::DictionaryGet {
                index_span,
                payload,
                collection,
                key,
                access,
                stored_nullable,
            } => {
                let expected = if stored_nullable {
                    mir::Type::NullableWritableSharedReference(payload)
                } else {
                    mir::Type::WritableSharedReference(payload)
                };
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected,
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
        }
        Ok(())
    }

    fn expand_nullable_writable_weak_reference_expression(
        &mut self,
        expression: mir::NullableWritableWeakReferenceExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableWritableWeakReferenceExpression::Null(payload) => {
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableWeakReference {
                        control: None,
                        payload,
                    },
                );
            }
            mir::NullableWritableWeakReferenceExpression::Weak(value) => {
                let payload = value.payload();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableWritableWeakSome(payload));
                frame
                    .tasks
                    .push(EvaluationTask::WritableWeakReference(value));
            }
            mir::NullableWritableWeakReferenceExpression::Local {
                payload,
                local,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableWritableWeakReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable writable weak expression read another local type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nullable writable weak expression changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableWeakReference { control, payload });
            }
            mir::NullableWritableWeakReferenceExpression::Property {
                payload,
                object,
                property,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::NullableWritableWeakReference {
                    control,
                    payload: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable writable weak property read another value type",
                    ));
                };
                if actual != payload {
                    return Err(InterpreterError::new(
                        "nullable writable weak property changed payload type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWritableWeakReference { control, payload });
            }
            mir::NullableWritableWeakReferenceExpression::Call {
                payload,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::NullableWritableWeakReference(payload)),
                span,
            )?,
            mir::NullableWritableWeakReferenceExpression::NullSafeCreate { payload, value } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishWritableNullSafeWeakCreation(
                        payload,
                        drop_receiver,
                    ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReference(*value));
            }
            mir::NullableWritableWeakReferenceExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullableWritableWeakCoalesce {
                        right: *right,
                        left_owned,
                        transfer,
                    });
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableWeakReference(*left));
            }
            mir::NullableWritableWeakReferenceExpression::DictionaryGet {
                index_span,
                payload,
                collection,
                key,
                access,
                stored_nullable,
            } => {
                let expected = if stored_nullable {
                    mir::Type::NullableWritableWeakReference(payload)
                } else {
                    mir::Type::WritableWeakReference(payload)
                };
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected,
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
        }
        Ok(())
    }

    fn expand_shared_reference_access_expression(
        &mut self,
        expression: mir::SharedReferenceAccessExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::SharedReferenceAccessExpression::Local {
                payload,
                local,
                writable,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::SharedReferenceAccess {
                    control,
                    payload: actual,
                    writable: actual_writable,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "shared access expression read another local type",
                    ));
                };
                if actual != payload || actual_writable != writable {
                    return Err(InterpreterError::new(
                        "shared access expression changed access type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReferenceAccess {
                        control,
                        payload,
                        writable,
                    });
            }
            mir::SharedReferenceAccessExpression::NullableLocalAssumeNonNull {
                payload,
                local,
                writable,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableSharedReferenceAccess {
                    control,
                    payload: actual,
                    writable: actual_writable,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "shared access narrowing read another local type",
                    ));
                };
                let control = control.ok_or_else(|| {
                    InterpreterError::new("shared access narrowing assumed an absent value")
                })?;
                if actual != payload || actual_writable != writable {
                    return Err(InterpreterError::new(
                        "shared access narrowing changed access type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReferenceAccess {
                        control,
                        payload,
                        writable,
                    });
            }
            mir::SharedReferenceAccessExpression::Property {
                payload,
                object,
                property,
                writable,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::SharedReferenceAccess {
                    control,
                    payload: actual,
                    writable: actual_writable,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "shared access property read another value type",
                    ));
                };
                if actual != payload || actual_writable != writable {
                    return Err(InterpreterError::new(
                        "shared access property changed access type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::SharedReferenceAccess {
                        control,
                        payload,
                        writable,
                    });
            }
            mir::SharedReferenceAccessExpression::CollectionIndex {
                index_span,
                positional,
                payload,
                collection,
                index,
                writable,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::CollectionIndexSharedAccess {
                        positional,
                        collection,
                        payload,
                        writable,
                        nullable: false,
                        remove,
                    });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::SharedReferenceAccessExpression::Call {
                payload,
                function,
                args,
                writable,
                span,
                ..
            } => {
                let ty = if writable {
                    mir::Type::WritableSharedReferenceAccess(payload)
                } else {
                    mir::Type::ReadonlySharedReferenceAccess(payload)
                };
                self.queue_call(function, args, ReturnExpectation::Value(ty), span)?;
            }
            mir::SharedReferenceAccessExpression::Acquire {
                payload,
                value,
                writable,
                span,
            } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::FinishSharedAccessAcquire {
                    payload,
                    writable,
                    drop_receiver,
                    span,
                });
                frame
                    .tasks
                    .push(EvaluationTask::WritableSharedReference(*value));
            }
        }
        Ok(())
    }

    fn expand_nullable_shared_reference_access_expression(
        &mut self,
        expression: mir::NullableSharedReferenceAccessExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullableSharedReferenceAccessExpression::Null { payload, writable } => {
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableSharedReferenceAccess {
                        control: None,
                        payload,
                        writable,
                    },
                );
            }
            mir::NullableSharedReferenceAccessExpression::Access(value) => {
                let ty = if value.writable() {
                    mir::Type::NullableWritableSharedReferenceAccess(value.payload())
                } else {
                    mir::Type::NullableReadonlySharedReferenceAccess(value.payload())
                };
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::WrapNullable(ty));
                frame
                    .tasks
                    .push(EvaluationTask::SharedReferenceAccess(*value));
            }
            mir::NullableSharedReferenceAccessExpression::Local {
                payload,
                local,
                writable,
                transfer,
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableSharedReferenceAccess {
                    control,
                    payload: actual,
                    writable: actual_writable,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable shared access expression read another local type",
                    ));
                };
                if actual != payload || actual_writable != writable {
                    return Err(InterpreterError::new(
                        "nullable shared access expression changed access type",
                    ));
                }
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableSharedReferenceAccess {
                        control,
                        payload,
                        writable,
                    },
                );
            }
            mir::NullableSharedReferenceAccessExpression::Property {
                payload,
                object,
                property,
                writable,
            } => {
                let value = self.read_property(object, property)?;
                let LocalValue::NullableSharedReferenceAccess {
                    control,
                    payload: actual,
                    writable: actual_writable,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable shared access property read another value type",
                    ));
                };
                if actual != payload || actual_writable != writable {
                    return Err(InterpreterError::new(
                        "nullable shared access property changed access type",
                    ));
                }
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableSharedReferenceAccess {
                        control,
                        payload,
                        writable,
                    },
                );
            }
            mir::NullableSharedReferenceAccessExpression::CollectionIndex {
                index_span,
                positional,
                payload,
                collection,
                index,
                writable,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::CollectionIndexSharedAccess {
                        positional,
                        collection,
                        payload,
                        writable,
                        nullable: true,
                        remove,
                    });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::NullableSharedReferenceAccessExpression::CollectionGet {
                index_span,
                collection,
                key,
                access,
                stored,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: stored.into_type(),
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableSharedReferenceAccessExpression::Call {
                payload,
                function,
                args,
                writable,
                span,
                ..
            } => {
                let ty = if writable {
                    mir::Type::NullableWritableSharedReferenceAccess(payload)
                } else {
                    mir::Type::NullableReadonlySharedReferenceAccess(payload)
                };
                self.queue_call(function, args, ReturnExpectation::Value(ty), span)?;
            }
            mir::NullableSharedReferenceAccessExpression::NullSafeAcquire {
                payload,
                value,
                writable,
                span,
            } => {
                let drop_receiver = value.owned_temporary();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishNullableSharedAccessAcquire {
                        payload,
                        writable,
                        drop_receiver,
                        span,
                    });
                frame
                    .tasks
                    .push(EvaluationTask::NullableWritableSharedReference(*value));
            }
        }
        Ok(())
    }

    fn expand_collection_expression(
        &mut self,
        expression: mir::CollectionExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::CollectionExpression::InterfaceReceiver { receiver, .. } => {
                let carrier = self.error_local(receiver)?;
                let value = self
                    .interface_collections
                    .get(&carrier.object)
                    .ok_or_else(|| {
                        InterpreterError::new("collection interface payload was destroyed")
                    })?
                    .clone()
                    .assume_non_null()?;
                self.push_local_value(LocalValue::Collection(value))?;
            }
            mir::CollectionExpression::IteratorSource { receiver, .. } => {
                let carrier = self.error_local(receiver)?;
                let (value, _) =
                    self.collection_iterators
                        .get(&carrier.object)
                        .ok_or_else(|| {
                            InterpreterError::new("cursor source was used after destruction")
                        })?;
                self.push_local_value(LocalValue::Collection(value.clone()))?;
            }
            mir::CollectionExpression::Local {
                collection,
                local,
                transfer,
                ..
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::Collection(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR collection expression used another local type",
                    ));
                };
                if value.ty != collection {
                    return Err(InterpreterError::new(
                        "MIR collection expression has another collection type",
                    ));
                }
                let value = value.assume_non_null()?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(value));
            }
            mir::CollectionExpression::Literal {
                collection,
                entries,
            } => {
                let keyed = entries
                    .iter()
                    .map(|entry| entry.key.is_some())
                    .collect::<Vec<_>>();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildCollection { collection, keyed });
                for entry in entries.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::Rvalue(entry.value));
                    if let Some(key) = entry.key {
                        frame.tasks.push(EvaluationTask::Rvalue(key));
                    }
                }
            }
            mir::CollectionExpression::Fill {
                collection,
                value,
                count,
                count_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildCollectionFill {
                    collection,
                    count_span,
                    initialize: false,
                });
                frame
                    .tasks
                    .push(EvaluationTask::Value(mir::ValueExpression::Integer(*count)));
                frame.tasks.push(EvaluationTask::Rvalue(*value));
            }
            mir::CollectionExpression::FinishConstruction { source, .. } => {
                let source = self
                    .current_frame_mut()?
                    .locals
                    .get_mut(source.0)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        InterpreterError::new("construction output was moved before finalization")
                    })?;
                let LocalValue::Collection(value) = source else {
                    return Err(InterpreterError::new(
                        "construction output is not a collection",
                    ));
                };
                order_collection_entries(
                    &self.program.collection_types[value.ty.0],
                    &mut value.entries_mut(),
                )?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(value));
            }
            mir::CollectionExpression::ConstructionCapacity {
                collection,
                count,
                count_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildCollectionFill {
                    collection,
                    count_span,
                    initialize: true,
                });
                frame
                    .tasks
                    .push(EvaluationTask::Value(mir::ValueExpression::Integer(*count)));
            }
            mir::CollectionExpression::Index {
                source,
                index,
                index_span,
                transfer,
                positional,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    positional,
                    collection: source,
                    index_span,
                    transfer,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::CollectionExpression::Property {
                collection,
                object,
                property,
                ..
            } => {
                let LocalValue::Collection(value) = self.read_property(object, property)? else {
                    return Err(InterpreterError::new(
                        "MIR collection property contains another value type",
                    ));
                };
                if value.ty != collection {
                    return Err(InterpreterError::new(
                        "MIR collection property has another collection type",
                    ));
                }
                let value = value.assume_non_null()?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(value));
            }
            mir::CollectionExpression::SharedAccessPayload {
                collection, access, ..
            } => {
                let value = self.shared_access_payload(access)?;
                let LocalValue::Collection(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR shared access payload is not a collection",
                    ));
                };
                if value.ty != collection {
                    return Err(InterpreterError::new(
                        "MIR shared access payload has another collection type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(value));
            }
            mir::CollectionExpression::From {
                collection,
                source,
                transfer,
                algebra,
            } => {
                if let Some((op, right)) = algebra {
                    let left = self.collection_local(source)?.clone();
                    let right = self.collection_local(right)?.clone();
                    let value_type = self.program.collection_types[left.ty.0].value;
                    let left_entries = left.entries();
                    let right_entries = right.entries();
                    let mut entries = Vec::new();
                    for (_, value) in left_entries.iter() {
                        let include = match op {
                            mir::SetAlgebraOp::Union => true,
                            mir::SetAlgebraOp::Intersect => {
                                right_entries.iter().any(|(_, candidate)| {
                                    collection_values_equal(value_type, candidate, value)
                                })
                            }
                            mir::SetAlgebraOp::Difference => {
                                !right_entries.iter().any(|(_, candidate)| {
                                    collection_values_equal(value_type, candidate, value)
                                })
                            }
                        };
                        if include {
                            entries.push((None, value.clone()));
                        }
                    }
                    if op == mir::SetAlgebraOp::Union {
                        for (_, value) in right_entries.iter() {
                            if !entries.iter().any(
                                |(_, candidate): &(Option<LocalValue>, LocalValue)| {
                                    collection_values_equal(value_type, candidate, value)
                                },
                            ) {
                                entries.push((None, value.clone()));
                            }
                        }
                    }
                    let definition = &self.program.collection_types[collection.0];
                    order_collection_entries(definition, &mut entries)?;
                    inline_value::retain_collection_claims(
                        &mut self.cancellation_states,
                        &entries,
                    )?;
                    self.current_frame_mut()?
                        .values
                        .push(EvaluationValue::Collection(CollectionValue::new(
                            collection, entries,
                        )));
                    return Ok(());
                }
                let source = if transfer {
                    self.current_frame_mut()?
                        .locals
                        .get_mut(source.0)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            InterpreterError::new(
                                "collection conversion source was moved before use",
                            )
                        })?
                } else {
                    read_local(&self.current_frame()?.locals, source)?.clone()
                };
                let LocalValue::Collection(source) = source else {
                    return Err(InterpreterError::new(
                        "collection conversion source is not a collection",
                    ));
                };
                let definition = self.program.collection_types[collection.0].clone();
                let mut entries = Vec::new();
                let mut drops = Vec::new();
                let source_entries = source.entries().clone();
                if !transfer {
                    inline_value::retain_collection_claims(
                        &mut self.cancellation_states,
                        &source_entries,
                    )?;
                }
                for (key, value) in source_entries {
                    if matches!(
                        definition.kind,
                        mir::CollectionKind::Set | mir::CollectionKind::SortedSet
                    ) && entries
                        .iter()
                        .any(|(_, current): &(Option<LocalValue>, LocalValue)| {
                            collection_values_equal(definition.value, current, &value)
                        })
                    {
                        if let Some(key) = key {
                            collect_owned_objects_from_value(key, &mut drops);
                        }
                        collect_owned_objects_from_value(value, &mut drops);
                    } else {
                        entries.push((key, value));
                    }
                }
                for drop in drops {
                    self.push_owned_drop_task(drop)?;
                }
                order_collection_entries(&definition, &mut entries)?;
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::new(
                        collection, entries,
                    )));
            }
            mir::CollectionExpression::BytesAllocate {
                collection,
                length,
                length_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AllocateBytes(collection, length_span));
                frame.tasks.push(EvaluationTask::Integer(*length));
            }
            mir::CollectionExpression::FromBytes { collection, source }
            | mir::CollectionExpression::BytesFromArray { collection, source } => {
                let entries = self.collection_local(source)?.entries().clone();
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::new(
                        collection, entries,
                    )));
            }
            mir::CollectionExpression::ReadFileBytes {
                collection,
                path,
                path_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::ReadFileBytes(collection, path_span));
                frame.tasks.push(EvaluationTask::String(*path));
            }
            mir::CollectionExpression::ForeignString {
                collection,
                text,
                span,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ForeignString {
                    collection,
                    span: Some(span),
                });
                frame.tasks.push(EvaluationTask::String(*text));
            }
            mir::CollectionExpression::ReadStdinBytes { collection } => {
                self.demand_input(host::InputDemand::All);
                let remaining = self.stdin[self.stdin_cursor..].to_vec();
                self.stdin_cursor = self.stdin.len();
                self.push_byte_collection(collection, &remaining)?;
            }
            mir::CollectionExpression::StringIntrinsic(call) => {
                self.queue_string_intrinsic(*call)?;
            }
            mir::CollectionExpression::Call {
                collection,
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::Collection(collection)),
                    span,
                )?;
            }
        }
        Ok(())
    }

    fn expand_nullable_collection_expression(
        &mut self,
        expression: mir::NullableCollectionExpression,
    ) -> Result<(), InterpreterError> {
        let collection = expression.collection();
        match expression {
            mir::NullableCollectionExpression::Null(_) => {
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::nullable(
                        collection, None,
                    )));
            }
            mir::NullableCollectionExpression::TryForeignString { text, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::ForeignString {
                    collection,
                    span: None,
                });
                frame.tasks.push(EvaluationTask::String(*text));
            }
            mir::NullableCollectionExpression::Collection(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableCollectionSome(collection));
                frame.tasks.push(EvaluationTask::Collection(value));
            }
            mir::NullableCollectionExpression::CollectionGet {
                source,
                key,
                index_span,
                access,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection: source,
                    expected: mir::Type::Collection(collection),
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullableCollectionExpression::Index {
                source,
                index,
                index_span,
                transfer,
                positional,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    positional,
                    collection: source,
                    index_span,
                    transfer,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
            }
            mir::NullableCollectionExpression::Local {
                local, transfer, ..
            } => {
                let value = if transfer {
                    self.current_frame_mut()?
                        .locals
                        .get_mut(local.0)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            InterpreterError::new(format!(
                                "MIR nullable collection local local{} was moved before use",
                                local.0
                            ))
                        })?
                } else {
                    read_local(&self.current_frame()?.locals, local)?.clone()
                };
                let LocalValue::Collection(value) = value else {
                    return Err(InterpreterError::new(
                        "MIR nullable collection expression used another local type",
                    ));
                };
                if value.ty != collection || !value.nullable {
                    return Err(InterpreterError::new(
                        "MIR nullable collection expression has another type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(value));
            }
            mir::NullableCollectionExpression::Property {
                object, property, ..
            } => {
                let LocalValue::Collection(value) = self.read_property(object, property)? else {
                    return Err(InterpreterError::new(
                        "MIR nullable collection property contains another value type",
                    ));
                };
                if value.ty != collection || !value.nullable {
                    return Err(InterpreterError::new(
                        "MIR nullable collection property has another type",
                    ));
                }
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(value));
            }
            mir::NullableCollectionExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::NullableCollection(collection)),
                    span,
                )?;
            }
            mir::NullableCollectionExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishNullableCollectionCoalesce {
                        right: *right,
                        transfer,
                    });
                frame.tasks.push(EvaluationTask::NullableCollection(*left));
            }
        }
        Ok(())
    }

    fn expand_nullable_class_expression(
        &mut self,
        expression: mir::NullableClassExpression,
    ) -> Result<(), InterpreterError> {
        let class = expression.class();
        match expression {
            mir::NullableClassExpression::Null(_) => self.push_nullable_class(class, None)?,
            mir::NullableClassExpression::Upcast { value, .. } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::NullableClass(*value));
            }
            mir::NullableClassExpression::Class(value) => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullableClassSome(class));
                frame.tasks.push(EvaluationTask::Class(value));
            }
            mir::NullableClassExpression::SharedPayload { reference, .. } => {
                let drop_receiver = reference.owned_temporary().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::FinishNullableSharedPayload(
                        class,
                        drop_receiver,
                    ));
                frame
                    .tasks
                    .push(EvaluationTask::NullableSharedReference(*reference));
            }
            mir::NullableClassExpression::Local {
                local, transfer, ..
            } => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullableClass {
                    object,
                    class: actual,
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable class local has another type",
                    ));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "nullable class local has another class",
                    ));
                }
                self.push_nullable_class(actual, object)?;
            }
            mir::NullableClassExpression::Property {
                object, property, ..
            } => {
                let LocalValue::NullableClass {
                    object,
                    class: actual,
                } = self.read_property(object, property)?
                else {
                    return Err(InterpreterError::new(
                        "nullable class property has another type",
                    ));
                };
                if !class_is_subtype(self.program, actual, class) {
                    return Err(InterpreterError::new(
                        "nullable class property has another class",
                    ));
                }
                self.push_nullable_class(actual, object)?;
            }
            mir::NullableClassExpression::Call {
                function,
                args,
                span,
                ..
            } => {
                self.queue_call(
                    function,
                    args,
                    ReturnExpectation::Value(mir::Type::NullableClass(class)),
                    span,
                )?;
            }
            mir::NullableClassExpression::NullSafeProperty {
                object, property, ..
            } => {
                let owned_receiver = object.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterNullSafeProperty {
                    property,
                    result: mir::Type::NullableClass(class),
                    owned_receiver,
                });
                frame.tasks.push(EvaluationTask::NullableClass(*object));
            }
            mir::NullableClassExpression::NullSafeCall {
                object,
                function,
                args,
                span,
                ..
            } => {
                let owned_receiver = object.owned_temporary_class();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::AfterNullSafeCall {
                    function,
                    args,
                    result: mir::Type::NullableClass(class),
                    owned_receiver,
                    call_site: span,
                });
                frame.tasks.push(EvaluationTask::NullableClass(*object));
            }
            mir::NullableClassExpression::Coalesce {
                left,
                right,
                transfer,
                ..
            } => {
                let left_owned = left.owned_temporary_class().is_some();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullableClassCoalesce {
                        right: *right,
                        left_owned,
                        transfer,
                    });
                frame.tasks.push(EvaluationTask::NullableClass(*left));
            }
            mir::NullableClassExpression::DictionaryGet {
                index_span,
                class,
                collection,
                key,
                access,
            } => {
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: mir::Type::Class(class),
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
        }
        Ok(())
    }

    fn expand_payload_enum_expression(
        &mut self,
        expression: mir::PayloadEnumExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::PayloadEnumExpression::Construct {
                ty, case, fields, ..
            } => {
                let field_count = fields.len();
                let frame = self.current_frame_mut()?;
                frame.tasks.push(EvaluationTask::BuildPayloadEnum {
                    ty,
                    case,
                    field_count,
                });
                for field in fields.into_iter().rev() {
                    frame.tasks.push(EvaluationTask::Rvalue(field));
                }
            }
            mir::PayloadEnumExpression::Use { ty, place, mode } => {
                self.queue_payload_enum_place(place, mir::Type::PayloadEnum(ty), mode)?;
            }
            mir::PayloadEnumExpression::Call {
                ty,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::PayloadEnum(ty)),
                span,
            )?,
            mir::PayloadEnumExpression::Coalesce { left, right, .. } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterPayloadEnumCoalesce { right: *right });
                frame.tasks.push(EvaluationTask::NullablePayloadEnum(*left));
            }
        }
        Ok(())
    }

    fn expand_nullable_payload_enum_expression(
        &mut self,
        expression: mir::NullablePayloadEnumExpression,
    ) -> Result<(), InterpreterError> {
        match expression {
            mir::NullablePayloadEnumExpression::Null(ty) => {
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullablePayloadEnum { ty, value: None });
            }
            mir::NullablePayloadEnumExpression::Value(value) => {
                let ty = value.ty();
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::BuildNullablePayloadEnumSome(ty));
                frame.tasks.push(EvaluationTask::PayloadEnum(value));
            }
            mir::NullablePayloadEnumExpression::Use { ty, place, mode } => {
                self.queue_payload_enum_place(place, mir::Type::NullablePayloadEnum(ty), mode)?;
            }
            mir::NullablePayloadEnumExpression::Call {
                ty,
                function,
                args,
                span,
                ..
            } => self.queue_call(
                function,
                args,
                ReturnExpectation::Value(mir::Type::NullablePayloadEnum(ty)),
                span,
            )?,
            mir::NullablePayloadEnumExpression::CollectionGet {
                index_span,
                ty,
                collection,
                key,
                access,
                mode,
                ..
            } => {
                let frame = self.current_frame_mut()?;
                if mode == mir::PayloadEnumUseMode::Copy && !access.removes_element() {
                    frame.tasks.push(EvaluationTask::RetainInlineClaims);
                }
                frame.tasks.push(EvaluationTask::DictionaryGet {
                    collection,
                    expected: mir::Type::PayloadEnum(ty),
                    access,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*key));
            }
            mir::NullablePayloadEnumExpression::Coalesce { left, right, .. } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::AfterNullablePayloadEnumCoalesce { right: *right });
                frame.tasks.push(EvaluationTask::NullablePayloadEnum(*left));
            }
        }
        Ok(())
    }

    fn queue_payload_enum_place(
        &mut self,
        place: mir::PayloadEnumPlace,
        expected: mir::Type,
        mode: mir::PayloadEnumUseMode,
    ) -> Result<(), InterpreterError> {
        let transfer = matches!(
            mode,
            mir::PayloadEnumUseMode::Move | mir::PayloadEnumUseMode::TransferOwnedCopy
        );
        let value = match place {
            mir::PayloadEnumPlace::Local(local) => self.read_or_take_local(local, transfer)?,
            mir::PayloadEnumPlace::NullableLocalAssumeNonNull(local) => {
                let value = self.read_or_take_local(local, transfer)?;
                let LocalValue::NullablePayloadEnum {
                    ty,
                    value: Some(value),
                } = value
                else {
                    return Err(InterpreterError::new(
                        "nullable payload enum local was absent after a presence proof",
                    ));
                };
                if expected != mir::Type::PayloadEnum(ty) {
                    return Err(InterpreterError::new(
                        "narrowed payload enum local has another enum type",
                    ));
                }
                LocalValue::PayloadEnum(value)
            }
            mir::PayloadEnumPlace::Static(id) => self
                .statics
                .get(id.0)
                .cloned()
                .ok_or_else(|| InterpreterError::new("payload enum static does not exist"))?,
            mir::PayloadEnumPlace::Property { object, property } if transfer => {
                self.take_property(object, property)?
            }
            mir::PayloadEnumPlace::Property { object, property } => {
                self.read_property(object, property)?
            }
            mir::PayloadEnumPlace::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                if mode == mir::PayloadEnumUseMode::Copy && !remove {
                    frame.tasks.push(EvaluationTask::RetainInlineClaims);
                }
                frame.tasks.push(EvaluationTask::LoadCollectionValue {
                    collection,
                    index_span,
                    transfer: remove,
                    positional,
                });
                frame.tasks.push(EvaluationTask::SetPanicSite(index_span));
                frame.tasks.push(EvaluationTask::Rvalue(*index));
                return Ok(());
            }
            mir::PayloadEnumPlace::MixedPayload { mixed } => {
                if transfer {
                    let value = self
                        .current_frame_mut()?
                        .locals
                        .get_mut(mixed.0)
                        .and_then(Option::take)
                        .ok_or_else(|| InterpreterError::new("mixed local was moved before use"))?;
                    let LocalValue::Mixed(MixedValue::PayloadEnum {
                        value,
                        owner,
                        payload_owned,
                    }) = value
                    else {
                        return Err(InterpreterError::new(
                            "MIR mixed payload is not a payload enum",
                        ));
                    };
                    if expected != mir::Type::PayloadEnum(value.ty) {
                        return Err(InterpreterError::new(
                            "MIR mixed payload enum has another enum type",
                        ));
                    }
                    if owner.get() != 1 || !payload_owned {
                        return Err(InterpreterError::new(
                            "mixed payload enum cannot transfer a shared ownership claim",
                        ));
                    }
                    owner.set(0);
                    LocalValue::PayloadEnum(*value)
                } else {
                    let mixed =
                        mixed_value_from_local(read_local(&self.current_frame()?.locals, mixed)?)
                            .ok_or_else(|| InterpreterError::new("mixed local is absent"))?;
                    let MixedValue::PayloadEnum { value, .. } = mixed else {
                        return Err(InterpreterError::new(
                            "MIR mixed payload is not a payload enum",
                        ));
                    };
                    if expected != mir::Type::PayloadEnum(value.ty) {
                        return Err(InterpreterError::new(
                            "MIR mixed payload enum has another enum type",
                        ));
                    }
                    LocalValue::PayloadEnum((**value).clone())
                }
            }
        };
        if mode == mir::PayloadEnumUseMode::Copy {
            inline_value::retain_owned_claims(&mut self.cancellation_states, &value)?;
        }
        self.push_local_value(value)
    }

    fn queue_assignment_origin(
        &mut self,
        function: &mir::Function,
        target: mir::LocalId,
        value: &mir::Rvalue,
    ) -> Result<(), InterpreterError> {
        // Parameters and capture bindings denote caller-owned places already.
        // Materialized borrowed aliases must instead inherit the initializer's
        // original place, and replace that provenance on each assignment.
        if !crate::native_closure_abi::local_needs_borrow_home(
            function,
            local_in(function, target)?,
        ) {
            return Ok(());
        }
        let origin = if value.borrows_move_value() {
            self.argument_place(value)?
        } else {
            None
        };
        self.current_frame_mut()?
            .tasks
            .push(EvaluationTask::AssignOrigin { target, origin });
        Ok(())
    }

    fn assign_result_origin(
        &mut self,
        function: &mir::Function,
        target: mir::LocalId,
        place: Option<InterpreterPlace>,
    ) -> Result<(), InterpreterError> {
        if crate::native_closure_abi::local_needs_borrow_home(function, local_in(function, target)?)
        {
            self.current_frame_mut()?.local_origins[target.0] = place;
        }
        Ok(())
    }

    fn evaluated_argument_places(
        &self,
        count: usize,
        mut places: Vec<Option<InterpreterPlace>>,
    ) -> Result<Vec<Option<InterpreterPlace>>, InterpreterError> {
        let values = &self.current_frame()?.values;
        let start = values.len().checked_sub(count).ok_or_else(|| {
            InterpreterError::new("call argument place evaluation produced too few values")
        })?;
        for (place, evaluated) in places.iter_mut().zip(&values.places[start..]) {
            if place.is_none() {
                *place = *evaluated;
            }
        }
        Ok(places)
    }

    fn queue_value_assignment(
        &mut self,
        target: mir::LocalId,
        value: mir::ValueExpression,
    ) -> Result<(), InterpreterError> {
        let frame = self.current_frame_mut()?;
        frame.tasks.push(EvaluationTask::Assign(target));
        frame.tasks.push(EvaluationTask::Value(value));
        Ok(())
    }

    fn place_for_local(&self, local: mir::LocalId) -> Result<InterpreterPlace, InterpreterError> {
        let frame = self.current_frame()?;
        let ty = local_in(function_in(self.program, frame.function)?, local)?.ty;
        let origin = frame.local_origins.get(local.0).ok_or_else(|| {
            InterpreterError::new(format!("MIR local local{} does not exist", local.0))
        })?;
        Ok(InterpreterPlace {
            storage: origin.map_or(
                InterpreterPlaceStorage::FrameLocal {
                    frame: frame.id,
                    local,
                },
                |origin| origin.storage,
            ),
            ty,
            payload_projection: origin.and_then(|origin| origin.payload_projection),
        })
    }

    // An interface entry or a nullable projection changes the representation,
    // not the storage whose lifetime the returned closure borrows.
    fn argument_place(
        &self,
        argument: &mir::Rvalue,
    ) -> Result<Option<InterpreterPlace>, InterpreterError> {
        let place = if argument.is_null_value() && argument.ty().has_move_ownership() {
            Some(InterpreterPlace {
                storage: InterpreterPlaceStorage::Absent(argument.ty()),
                ty: argument.ty(),
                payload_projection: None,
            })
        } else if let Some(local) = argument.direct_place_local() {
            Some(self.place_for_local(local)?)
        } else if let Some(crate::native_closure_abi::BorrowHomePlace::Static(id)) =
            crate::native_closure_abi::direct_borrow_home_place(argument)
        {
            Some(InterpreterPlace {
                storage: InterpreterPlaceStorage::Static(id),
                ty: self.program.statics[id.0].ty,
                payload_projection: None,
            })
        } else if let Some(crate::native_closure_abi::BorrowHomePlace::Local {
            local,
            projection:
                crate::native_closure_abi::BorrowHomeProjection::Direct
                | crate::native_closure_abi::BorrowHomeProjection::MixedPayload(_),
        }) = crate::native_closure_abi::direct_borrow_home_place(argument)
        {
            Some(self.place_for_local(local)?)
        } else if let Some(value) = crate::native_shared::Expression::from_rvalue(argument) {
            self.shared_argument_place(value)?
        } else {
            match argument {
                mir::Rvalue::Class(mir::ClassExpression::Upcast { value, .. }) => {
                    self.argument_place(&mir::Rvalue::Class((**value).clone()))?
                }
                mir::Rvalue::NullableClass(mir::NullableClassExpression::Upcast {
                    value, ..
                }) => self.argument_place(&mir::Rvalue::NullableClass((**value).clone()))?,
                mir::Rvalue::Class(mir::ClassExpression::FileReadinessSource { class, file }) => {
                    let LocalValue::Class { object, .. } =
                        read_local(&self.current_frame()?.locals, *file)?
                    else {
                        return Err(InterpreterError::new("readiness source has no file owner"));
                    };
                    Some(InterpreterPlace {
                        storage: InterpreterPlaceStorage::ReadinessSource {
                            source: readiness_set::Source::File(*object),
                            class: *class,
                        },
                        ty: argument.ty(),
                        payload_projection: None,
                    })
                }
                mir::Rvalue::Class(mir::ClassExpression::StandardReadinessSource {
                    class,
                    stream,
                    ..
                }) => Some(InterpreterPlace {
                    storage: InterpreterPlaceStorage::ReadinessSource {
                        source: readiness_set::Source::Standard(*stream),
                        class: *class,
                    },
                    ty: argument.ty(),
                    payload_projection: None,
                }),
                mir::Rvalue::Class(mir::ClassExpression::Property {
                    object, property, ..
                })
                | mir::Rvalue::NullableClass(mir::NullableClassExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::Collection(mir::CollectionExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::NullableCollection(mir::NullableCollectionExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::Mixed(mir::MixedExpression::Property {
                    object, property, ..
                })
                | mir::Rvalue::NullableMixed(mir::NullableMixedExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::Function(mir::FunctionExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::NullableFunction(mir::NullableFunctionExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::String(mir::StringExpression::Property {
                    object, property, ..
                })
                | mir::Rvalue::NullableString(mir::NullableStringExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::NullableScalar(mir::NullableScalarExpression::Property {
                    object,
                    property,
                    ..
                })
                | mir::Rvalue::PayloadEnum(mir::PayloadEnumExpression::Use {
                    place: mir::PayloadEnumPlace::Property { object, property },
                    ..
                })
                | mir::Rvalue::NullablePayloadEnum(mir::NullablePayloadEnumExpression::Use {
                    place: mir::PayloadEnumPlace::Property { object, property },
                    ..
                }) => Some(self.place_for_property(*object, *property)?),
                mir::Rvalue::Value(value) => {
                    if let mir::ValueExpression::Inline(
                        mir::InlineValueExpression::InterfaceReceiver { receiver, .. },
                    ) = value
                    {
                        return Ok(Some(self.place_for_local(*receiver)?));
                    }
                    let operand = match value {
                        mir::ValueExpression::Integer(mir::IntegerExpression::Use {
                            operand,
                            ..
                        })
                        | mir::ValueExpression::Float(mir::FloatExpression::Use {
                            operand, ..
                        })
                        | mir::ValueExpression::Bool(mir::BoolExpression::Use { operand })
                        | mir::ValueExpression::Enum(mir::EnumExpression::Use {
                            operand, ..
                        })
                        | mir::ValueExpression::Inline(mir::InlineValueExpression::Use {
                            operand,
                            ..
                        }) => Some(operand),
                        _ => None,
                    };
                    match operand {
                        Some(mir::Operand::Property { object, property }) => {
                            Some(self.place_for_property(*object, *property)?)
                        }
                        _ => None,
                    }
                }
                mir::Rvalue::NullableClass(mir::NullableClassExpression::Class(value)) => {
                    self.argument_place(&mir::Rvalue::Class(value.clone()))?
                }
                mir::Rvalue::NullableScalar(mir::NullableScalarExpression::Value(value)) => {
                    self.argument_place(&mir::Rvalue::Value(value.clone()))?
                }
                mir::Rvalue::NullableString(mir::NullableStringExpression::String(value)) => {
                    self.argument_place(&mir::Rvalue::String(value.clone()))?
                }
                mir::Rvalue::NullableCollection(mir::NullableCollectionExpression::Collection(
                    value,
                )) => self.argument_place(&mir::Rvalue::Collection(value.clone()))?,
                mir::Rvalue::NullableFunction(mir::NullableFunctionExpression::Present(value)) => {
                    self.argument_place(&mir::Rvalue::Function(value.clone()))?
                }
                mir::Rvalue::Function(mir::FunctionExpression::AssumePresent { value, .. }) => {
                    self.argument_place(&mir::Rvalue::NullableFunction((**value).clone()))?
                }
                mir::Rvalue::NullableMixed(mir::NullableMixedExpression::Mixed(value)) => {
                    self.argument_place(&mir::Rvalue::Mixed(value.clone()))?
                }
                mir::Rvalue::NullablePayloadEnum(mir::NullablePayloadEnumExpression::Value(
                    value,
                )) => self.argument_place(&mir::Rvalue::PayloadEnum(value.clone()))?,
                mir::Rvalue::Class(mir::ClassExpression::InterfaceReceiver {
                    receiver, ..
                })
                | mir::Rvalue::Collection(mir::CollectionExpression::InterfaceReceiver {
                    receiver,
                    ..
                }) => Some(self.place_for_local(*receiver)?),
                mir::Rvalue::Class(mir::ClassExpression::InterfacePayload { local, .. })
                | mir::Rvalue::Interface(mir::InterfaceExpression {
                    value: mir::InterfaceValue::NarrowedLocal { local, .. },
                    ..
                }) => Some(self.place_for_local(*local)?),
                mir::Rvalue::Interface(mir::InterfaceExpression { value, .. }) => {
                    self.interface_argument_place(value)?
                }
                mir::Rvalue::NullableInterface(mir::NullableInterfaceExpression {
                    value, ..
                }) => match value {
                    mir::NullableInterfaceValue::Present(value) => {
                        self.interface_argument_place(value)?
                    }
                    mir::NullableInterfaceValue::Property {
                        object, property, ..
                    } => Some(self.place_for_property(*object, *property)?),
                    mir::NullableInterfaceValue::Upcast { source, .. } => {
                        self.argument_place(&mir::Rvalue::NullableInterface((**source).clone()))?
                    }
                    _ => None,
                },
                _ => None,
            }
        };
        Ok(place.map(|place| InterpreterPlace {
            ty: argument.ty(),
            ..place
        }))
    }

    fn shared_argument_place(
        &self,
        value: crate::native_shared::Expression<'_>,
    ) -> Result<Option<InterpreterPlace>, InterpreterError> {
        use crate::native_shared::Operation;
        match value.operation() {
            Operation::Local { local, .. } => self.place_for_local(local).map(Some),
            Operation::Property { object, property } => {
                self.place_for_property(object, property).map(Some)
            }
            Operation::Present(value) => self.shared_argument_place(value),
            _ => Ok(None),
        }
    }

    fn interface_argument_place(
        &self,
        value: &mir::InterfaceValue,
    ) -> Result<Option<InterpreterPlace>, InterpreterError> {
        match value {
            mir::InterfaceValue::Property {
                object, property, ..
            } => self.place_for_property(*object, *property).map(Some),
            mir::InterfaceValue::FromClass { object, .. } => {
                self.argument_place(&mir::Rvalue::Class((**object).clone()))
            }
            mir::InterfaceValue::FromNullableClass { object, .. } => {
                self.argument_place(&mir::Rvalue::NullableClass((**object).clone()))
            }
            mir::InterfaceValue::FromValue { value, .. } => self.argument_place(value),
            mir::InterfaceValue::Upcast { source, .. } => {
                self.argument_place(&mir::Rvalue::Interface((**source).clone()))
            }
            mir::InterfaceValue::Local { local, .. }
            | mir::InterfaceValue::NullableLocalAssumeNonNull { local, .. }
            | mir::InterfaceValue::NarrowedLocal { local, .. } => {
                self.place_for_local(*local).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn place_for_property(
        &self,
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
    ) -> Result<InterpreterPlace, InterpreterError> {
        let object = match self.read_local_value(object)? {
            LocalValue::Class { object, .. }
            | LocalValue::NullableClass {
                object: Some(object),
                ..
            } => object,
            _ => {
                return Err(InterpreterError::new(
                    "borrowed property source is not a class",
                ));
            }
        };
        if let Some(place) = self
            .heap
            .get(&object)
            .and_then(|object| object.retained_places.get(&property.index))
        {
            return Ok(*place);
        }
        let storage = InterpreterPlaceStorage::ObjectProperty { object, property };
        Ok(InterpreterPlace {
            storage,
            ty: self.place_storage_type(storage)?,
            payload_projection: None,
        })
    }

    fn argument_places(
        &self,
        args: &[mir::Rvalue],
        modes: impl Iterator<Item = mir::FunctionParameterMode>,
    ) -> Result<Vec<Option<InterpreterPlace>>, InterpreterError> {
        args.iter()
            .zip(modes)
            .map(|(argument, mode)| {
                if mode == mir::FunctionParameterMode::Take {
                    return Ok(None);
                }
                self.argument_place(argument)
            })
            .collect()
    }

    fn direct_call_argument_places(
        &self,
        callee: &mir::Function,
        args: &[mir::Rvalue],
        parameter_offset: usize,
    ) -> Result<Vec<Option<InterpreterPlace>>, InterpreterError> {
        self.argument_places(
            args,
            callee
                .parameter_modes
                .iter()
                .copied()
                .skip(parameter_offset),
        )
    }

    fn indirect_call_argument_places(
        &self,
        function_type: mir::FunctionTypeId,
        args: &[mir::Rvalue],
    ) -> Result<Vec<Option<InterpreterPlace>>, InterpreterError> {
        let definition = self
            .program
            .function_types
            .get(function_type.0)
            .filter(|candidate| candidate.id == function_type)
            .ok_or_else(|| InterpreterError::new("function type does not exist"))?;
        self.argument_places(
            args,
            definition.parameters.iter().map(|parameter| parameter.mode),
        )
    }

    fn queue_call(
        &mut self,
        function: mir::FunctionId,
        args: Vec<mir::Rvalue>,
        expectation: ReturnExpectation,
        call_site: Span,
    ) -> Result<(), InterpreterError> {
        let callee = function_in(self.program, function)?;
        let temporary_arg_drops = temporary_argument_drop_order(&args, callee, 0, |_| false)?;
        let argument_places = self.direct_call_argument_places(callee, &args, 0)?;
        let frame = self.current_frame_mut()?;
        frame.tasks.push(EvaluationTask::Invoke {
            function,
            argument_count: args.len(),
            argument_places,
            expectation,
            temporary_arg_drops,
            call_site,
        });
        for argument in args.into_iter().rev() {
            frame.tasks.push(EvaluationTask::Rvalue(argument));
        }
        Ok(())
    }

    fn queue_null_safe_call(
        &mut self,
        object: usize,
        class: crate::class_layout::ClassId,
        function: mir::FunctionId,
        args: Vec<mir::Rvalue>,
        nullable_result: mir::Type,
        call_site: Span,
    ) -> Result<(), InterpreterError> {
        let callee = function_in(self.program, function)?;
        let non_nullable_result = non_nullable_type(nullable_result)
            .ok_or_else(|| InterpreterError::new("null-safe call result is not nullable"))?;
        let mir::ReturnType::Value(result) = callee.return_type else {
            return Err(InterpreterError::new(
                "null-safe value call targeted a void method",
            ));
        };
        if result != non_nullable_result && result != nullable_result {
            return Err(InterpreterError::new(
                "null-safe call result does not match the requested nullable type",
            ));
        }
        let temporary_arg_drops = temporary_argument_drop_order(&args, callee, 1, |_| false)?
            .into_iter()
            .map(|index| index + 1)
            .collect();
        let mut argument_places = self.direct_call_argument_places(callee, &args, 1)?;
        argument_places.insert(0, None);
        let frame = self.current_frame_mut()?;
        frame.values.push(EvaluationValue::Class { object, class });
        if result == non_nullable_result {
            frame
                .tasks
                .push(EvaluationTask::WrapNullable(nullable_result));
        }
        frame.tasks.push(EvaluationTask::Invoke {
            function,
            argument_count: args.len() + 1,
            argument_places,
            expectation: ReturnExpectation::Value(result),
            temporary_arg_drops,
            call_site,
        });
        for argument in args.into_iter().rev() {
            frame.tasks.push(EvaluationTask::Rvalue(argument));
        }
        Ok(())
    }

    fn queue_null_safe_statement_call(
        &mut self,
        object: usize,
        class: crate::class_layout::ClassId,
        function: mir::FunctionId,
        args: Vec<mir::Rvalue>,
        call_site: Span,
    ) -> Result<(), InterpreterError> {
        let callee = function_in(self.program, function)?;
        let expectation = match callee.return_type {
            mir::ReturnType::Void => ReturnExpectation::Void,
            mir::ReturnType::Value(ty) => ReturnExpectation::Discard(ty),
        };
        let temporary_arg_drops = temporary_argument_drop_order(&args, callee, 1, |_| false)?
            .into_iter()
            .map(|index| index + 1)
            .collect();
        let mut argument_places = self.direct_call_argument_places(callee, &args, 1)?;
        argument_places.insert(0, None);
        let frame = self.current_frame_mut()?;
        frame.values.push(EvaluationValue::Class { object, class });
        frame.tasks.push(EvaluationTask::Invoke {
            function,
            argument_count: args.len() + 1,
            argument_places,
            expectation,
            temporary_arg_drops,
            call_site,
        });
        for argument in args.into_iter().rev() {
            frame.tasks.push(EvaluationTask::Rvalue(argument));
        }
        Ok(())
    }

    fn push_frame(
        &mut self,
        function_id: mir::FunctionId,
        args: &[LocalValue],
        argument_places: &[Option<InterpreterPlace>],
        caller_expectation: Option<ReturnExpectation>,
        entered_from: Option<Span>,
    ) -> Result<(), InterpreterError> {
        if let Some(limit) = self.limits.max_call_frames {
            if self.frames.len() >= limit {
                return Err(InterpreterError::new(format!(
                    "MIR interpreter reached the explicit test call-frame limit of {limit}"
                )));
            }
        }

        let function = function_in(self.program, function_id)?;
        if args.len() != function.params.len() {
            return Err(InterpreterError::new(format!(
                "MIR function {} expected {} argument(s), got {}",
                function.name,
                function.params.len(),
                args.len()
            )));
        }
        if argument_places.len() != args.len() {
            return Err(InterpreterError::new(format!(
                "MIR function {} received {} argument place(s) for {} argument(s)",
                function.name,
                argument_places.len(),
                args.len()
            )));
        }
        let mut locals = vec![None; function.locals.len()];
        let mut local_origins = vec![None; function.locals.len()];
        for (index, local) in function.locals.iter().enumerate() {
            if local.id != mir::LocalId(index) {
                return Err(InterpreterError::new(format!(
                    "MIR function {} local slot {index} contains local{}",
                    function.name, local.id.0
                )));
            }
        }
        let parameter_offset = usize::from(function.closure.is_some());
        let returned_source = function.return_borrow.map(|borrow| {
            crate::native_closure_abi::return_borrow_argument_index(
                borrow,
                function.receiver_mode.is_some(),
            ) + parameter_offset
        });
        for (index, ((parameter, value), origin)) in function
            .params
            .iter()
            .zip(args.iter().cloned())
            .zip(argument_places.iter().copied())
            .enumerate()
        {
            let _ = assign_local(
                self.program,
                &function.locals,
                &mut locals,
                *parameter,
                value,
            )?;
            // Native call policy distinguishes private Copy slots from borrowed storage.
            let keeps_home = crate::native_closure_abi::parameter_uses_borrow_home(
                function.locals[parameter.0].ty,
                function.parameter_modes[index],
            ) || function.retains_writable_input(*parameter)
                || returned_source == Some(index);
            local_origins[parameter.0] = if keeps_home { origin } else { None };
        }
        block_in(function, function.entry_block)?;
        let frame_id = self.next_frame;
        self.next_frame = self
            .next_frame
            .checked_add(1)
            .ok_or_else(|| InterpreterError::new("MIR interpreter frame identity overflow"))?;
        let active_panic_site = if function.owns_diagnostic_frame() {
            function.source_span
        } else {
            self.current_frame()?.active_panic_site
        };
        self.frames.push(CallFrame {
            id: frame_id,
            function: function_id,
            block: function.entry_block,
            statement_index: 0,
            entered_block: false,
            locals,
            local_origins,
            tasks: Vec::new(),
            values: EvaluationStack::default(),
            returned_place: None,
            statement_temporary_drops: Vec::new(),
            caller_expectation,
            checked_continuation: None,
            indirect_continuation: None,
            entered_from,
            active_panic_site,
            closure_environment: None,
            consume_closure_environment: false,
            foreign_caller: None,
        });
        Ok(())
    }

    fn resolve_virtual_function(
        &self,
        function: mir::FunctionId,
        args: &[LocalValue],
    ) -> Result<mir::FunctionId, InterpreterError> {
        let callee = function_in(self.program, function)?;
        let Some(slot) = callee.virtual_slot else {
            return Ok(function);
        };
        let Some(LocalValue::Class { object, .. }) = args.first() else {
            return Err(InterpreterError::new(
                "virtual method call has no class receiver",
            ));
        };
        let dynamic_class = self
            .heap
            .get(object)
            .ok_or_else(|| InterpreterError::new("virtual receiver is not allocated"))?
            .class;
        class_in(self.program, dynamic_class)?
            .virtual_methods
            .get(slot as usize)
            .and_then(|entry| entry.implementation)
            .ok_or_else(|| InterpreterError::new("virtual method slot does not exist"))
    }

    fn push_checked_frame(
        &mut self,
        function_id: mir::FunctionId,
        args: &[LocalValue],
        argument_places: &[Option<InterpreterPlace>],
        continuation: CheckedContinuation,
        entered_from: Span,
    ) -> Result<(), InterpreterError> {
        self.push_frame(function_id, args, argument_places, None, Some(entered_from))?;
        self.frames
            .last_mut()
            .expect("checked frame was just pushed")
            .checked_continuation = Some(continuation);
        Ok(())
    }

    fn interface_call_entry(
        &self,
        callee: &mir::IndirectCallee,
    ) -> Result<Option<mir::FunctionId>, InterpreterError> {
        let mir::IndirectCallee::InterfaceMethod {
            receiver,
            interface,
            slot,
        } = callee
        else {
            return Ok(None);
        };
        let frame = self.current_frame()?;
        let LocalValue::Error(value) = read_local(&frame.locals, *receiver)? else {
            return Err(InterpreterError::new(
                "interface call receiver is not an interface carrier",
            ));
        };
        let vtable = self
            .program
            .interface_vtables
            .get(value.vtable.0)
            .filter(|vtable| vtable.interface == *interface)
            .ok_or_else(|| {
                InterpreterError::new("interface call receiver has an incompatible vtable")
            })?;
        vtable
            .methods
            .get(*slot)
            .copied()
            .map(Some)
            .ok_or_else(|| InterpreterError::new("interface call requirement slot does not exist"))
    }

    #[allow(clippy::too_many_arguments)]
    fn push_indirect_frame(
        &mut self,
        callee: LocalValue,
        function_type: mir::FunctionTypeId,
        invocation_mode: mir::FunctionInvocationMode,
        args: &[LocalValue],
        argument_places: &[Option<InterpreterPlace>],
        continuation: Option<(Option<mir::LocalId>, mir::BlockId)>,
        checked_continuation: Option<CheckedContinuation>,
        call_site: Span,
    ) -> Result<(), InterpreterError> {
        let LocalValue::Function(callee) = callee else {
            return Err(InterpreterError::new(
                "indirect invocation callee is not a function value",
            ));
        };
        if callee.function_type != function_type {
            return Err(InterpreterError::new(
                "indirect invocation changed structural function type",
            ));
        }
        let descriptor = self
            .program
            .closure_descriptors
            .get(callee.descriptor.0)
            .filter(|candidate| candidate.id == callee.descriptor)
            .ok_or_else(|| InterpreterError::new("closure descriptor does not exist"))?;
        if descriptor.invocation_mode != invocation_mode {
            return Err(InterpreterError::new(
                "indirect invocation mode disagrees with closure descriptor",
            ));
        }
        if invocation_mode == mir::FunctionInvocationMode::Once
            && callee.environment.is_some()
            && !callee.owns_environment
        {
            return Err(InterpreterError::new(
                "once closure invocation borrowed its environment",
            ));
        }
        let mut frame_args = Vec::with_capacity(args.len() + 1);
        frame_args.push(LocalValue::ClosureEnvironment(callee.environment));
        frame_args.extend(args.iter().cloned());
        let mut frame_argument_places = Vec::with_capacity(argument_places.len() + 1);
        frame_argument_places.push(None);
        frame_argument_places.extend(argument_places.iter().copied());
        self.push_frame(
            descriptor.entry_function,
            &frame_args,
            &frame_argument_places,
            None,
            Some(call_site),
        )?;
        let frame = self
            .frames
            .last_mut()
            .expect("indirect closure frame was just pushed");
        frame.indirect_continuation = continuation;
        frame.checked_continuation = checked_continuation;
        frame.consume_closure_environment = invocation_mode == mir::FunctionInvocationMode::Once;
        Ok(())
    }

    fn finish_indirect_continuation(
        &mut self,
        target: mir::BlockId,
        assignment: Option<(mir::LocalId, LocalValue)>,
        place: Option<InterpreterPlace>,
    ) -> Result<(), InterpreterError> {
        let caller_id = self.current_frame()?.function;
        let caller = function_in(self.program, caller_id)?;
        block_in(caller, target)?;
        if let Some((local, value)) = assignment {
            self.assign_result_origin(caller, local, place)?;
            let old = assign_local(
                self.program,
                &caller.locals,
                &mut self.current_frame_mut()?.locals,
                local,
                value,
            )?;
            if old.is_some() && local_in(caller, local)?.owned {
                return Err(InterpreterError::new(
                    "indirect call overwrote an occupied owned result local",
                ));
            }
        }
        let caller = self.current_frame_mut()?;
        caller.block = target;
        caller.statement_index = 0;
        caller.entered_block = false;
        Ok(())
    }

    fn closure_environment_field_index(
        &self,
        environment: ClosureEnvironmentHandle,
        field: mir::ClosureEnvironmentFieldId,
    ) -> Result<usize, InterpreterError> {
        let value = self
            .closure_environments
            .get(&environment)
            .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?;
        let layout = self
            .program
            .closure_environment_layouts
            .get(value.layout.0)
            .filter(|candidate| candidate.id == value.layout)
            .ok_or_else(|| InterpreterError::new("closure environment layout does not exist"))?;
        layout
            .fields
            .iter()
            .position(|candidate| candidate.id == field)
            .ok_or_else(|| InterpreterError::new("closure environment field does not exist"))
    }

    fn place_storage_type(
        &self,
        storage: InterpreterPlaceStorage,
    ) -> Result<mir::Type, InterpreterError> {
        match storage {
            InterpreterPlaceStorage::Static(id) => Ok(self.program.statics[id.0].ty),
            InterpreterPlaceStorage::Absent(ty) => Ok(ty),
            InterpreterPlaceStorage::ReadinessSource { class, .. }
            | InterpreterPlaceStorage::RuntimeObject { class, .. } => Ok(mir::Type::Class(class)),
            InterpreterPlaceStorage::ReadinessMember { ty, .. } => Ok(ty),
            InterpreterPlaceStorage::CollectionElement(place) => Ok(place.ty),
            InterpreterPlaceStorage::ObjectProperty { property, .. } => {
                class_in(self.program, property.class)?
                    .properties
                    .get(property.index)
                    .filter(|definition| definition.id == property)
                    .map(|definition| definition.ty)
                    .ok_or_else(|| InterpreterError::new("borrowed property source does not exist"))
            }
            InterpreterPlaceStorage::FrameLocal { frame, local } => {
                let frame = self
                    .frames
                    .iter()
                    .find(|candidate| candidate.id == frame)
                    .ok_or_else(|| {
                        InterpreterError::new("closure capture source frame is unavailable")
                    })?;
                Ok(local_in(function_in(self.program, frame.function)?, local)?.ty)
            }
            InterpreterPlaceStorage::EnvironmentField { environment, field } => {
                let index = self.closure_environment_field_index(environment, field)?;
                Ok(self.program.closure_environment_layouts[environment.layout.0].fields[index].ty)
            }
        }
    }

    fn class_value_type(
        &self,
        object: usize,
        class: crate::class_layout::ClassId,
    ) -> Result<crate::class_layout::ClassId, InterpreterError> {
        let view = class_in(self.program, class)?;
        if view.inline_copy_type().is_some() {
            return Ok(class);
        }
        if view.source_span.source == crate::compiler_known_stream::SOURCE_ID
            && crate::compiler_known_stream::is_pending_request(&view.name)
        {
            let request = self.pending_requests.get(&object).ok_or_else(|| {
                InterpreterError::new("pending request is outside its callback lifetime")
            })?;
            if request.reading != (view.name == crate::compiler_known_stream::READ_REQUEST) {
                return Err(InterpreterError::new(
                    "pending request changed its direction",
                ));
            }
            return Ok(class);
        }
        if view.name == crate::compiler_known_stream::READINESS_SOURCE
            && view.source_span.source == crate::compiler_known_stream::SOURCE_ID
        {
            if !self.file_owners.contains_key(&object)
                && !self.standard_source_homes.contains(&object)
            {
                return Err(InterpreterError::new("readiness source has no live owner"));
            }
            // Opaque source homes borrow owner storage, not its nominal type.
            return Ok(class);
        }
        let owner = self
            .heap
            .get(&object)
            .ok_or_else(|| InterpreterError::new("borrowed class source was destroyed"))?;
        Ok(owner.class)
    }

    // The native home points at a representation, not necessarily the callee's
    // representation. Keep that distinction in the interpreter too: reads view
    // the same value and writes restore the storage's declared representation.
    // This does not acquire ownership or change the captured source's lifetime.
    fn project_place_value(
        &self,
        value: LocalValue,
        ty: mir::Type,
    ) -> Result<LocalValue, InterpreterError> {
        if local_value_matches_type(self.program, ty, &value) {
            return Ok(value);
        }
        let stored_type = local_value_type(self.program, &value);
        if matches!(
            ty,
            mir::Type::Class(_)
                | mir::Type::NullableClass(_)
                | mir::Type::Interface(_)
                | mir::Type::NullableInterface(_)
                | mir::Type::Function(_)
                | mir::Type::NullableFunction(_)
                | mir::Type::PayloadEnum(_)
                | mir::Type::NullablePayloadEnum(_)
        ) {
            if let Some(mixed) = mixed_value_from_local(&value) {
                let payload = match mixed {
                    MixedValue::Class { object, class, .. } => LocalValue::Class {
                        object: *object,
                        class: *class,
                    },
                    MixedValue::Interface { value, .. } => LocalValue::Error(*value),
                    MixedValue::Function { value, .. } => {
                        let mut value = value.clone();
                        value.owns_environment = false;
                        LocalValue::Function(value)
                    }
                    MixedValue::PayloadEnum { value, .. } => {
                        LocalValue::PayloadEnum((**value).clone())
                    }
                    _ => {
                        return Err(InterpreterError::new(
                            "borrowed mixed payload does not match its requested view",
                        ));
                    }
                };
                return self.project_place_value(payload, ty);
            }
        }
        let inline = if matches!(
            ty,
            mir::Type::Interface(_) | mir::Type::NullableInterface(_)
        ) {
            inline_value::nominal_parts(&value)?
        } else {
            None
        };
        let nominal = if let Some((class, object)) = inline {
            Some((object, Some(mir::ImplementingType::Class(class))))
        } else {
            match &value {
                LocalValue::Class { object, class } => {
                    Some((Some(*object), Some(mir::ImplementingType::Class(*class))))
                }
                LocalValue::NullableClass { object, class } => {
                    Some((*object, Some(mir::ImplementingType::Class(*class))))
                }
                LocalValue::Error(carrier) => Some((
                    Some(carrier.object),
                    Some(self.program.interface_vtables[carrier.vtable.0].implementing_type),
                )),
                LocalValue::NullableError { value, .. } => Some((
                    value.map(|carrier| carrier.object),
                    value.map(|carrier| {
                        self.program.interface_vtables[carrier.vtable.0].implementing_type
                    }),
                )),
                LocalValue::Collection(collection) => Some((
                    collection
                        .present
                        .then_some(Rc::as_ptr(&collection.entries) as usize),
                    Some(mir::ImplementingType::Collection(collection.ty)),
                )),
                _ => None,
            }
        };
        if let Some((object, implementing)) = nominal {
            match ty {
                mir::Type::Scalar(mir::ScalarType::Inline(inline))
                | mir::Type::NullableScalar(mir::ScalarType::Inline(inline)) => {
                    if object.is_some()
                        && inline.nominal_class().map(mir::ImplementingType::Class) != implementing
                    {
                        return Err(InterpreterError::new(
                            "borrowed place has an incompatible inline view",
                        ));
                    }
                    let value = object.map(|bits| {
                        mir::ScalarValue::Inline(crate::inline_value::InlineValue {
                            ty: inline,
                            bits: bits as u128,
                        })
                    });
                    if matches!(ty, mir::Type::NullableScalar(_)) {
                        return Ok(LocalValue::NullableScalar {
                            ty: mir::ScalarType::Inline(inline),
                            value,
                        });
                    }
                    if let Some(value) = value {
                        return Ok(LocalValue::Scalar(value));
                    }
                }
                mir::Type::Class(class) | mir::Type::NullableClass(class) => {
                    if let Some(object) = object {
                        let actual = match implementing {
                            Some(mir::ImplementingType::Class(class)) => {
                                self.class_value_type(object, class)?
                            }
                            _ => {
                                return Err(InterpreterError::new(
                                    "borrowed place has an incompatible class view",
                                ));
                            }
                        };
                        if !class_is_subtype(self.program, actual, class) {
                            return Err(InterpreterError::new(
                                "borrowed place has an incompatible class view",
                            ));
                        }
                        return Ok(if matches!(ty, mir::Type::NullableClass(_)) {
                            LocalValue::NullableClass {
                                object: Some(object),
                                class: actual,
                            }
                        } else {
                            LocalValue::Class {
                                object,
                                class: actual,
                            }
                        });
                    }
                    if matches!(ty, mir::Type::NullableClass(_)) {
                        return Ok(LocalValue::NullableClass {
                            object: None,
                            class,
                        });
                    }
                }
                mir::Type::Interface(interface) | mir::Type::NullableInterface(interface) => {
                    let carrier = object
                        .map(|object| {
                            let implementing = match implementing {
                                Some(mir::ImplementingType::Class(class)) => {
                                    mir::ImplementingType::Class(
                                        self.class_value_type(object, class)?,
                                    )
                                }
                                Some(implementing) => implementing,
                                None => {
                                    return Err(InterpreterError::new(
                                        "borrowed interface source has no payload type",
                                    ));
                                }
                            };
                            let vtable = self
                                .program
                                .interface_vtable(implementing, interface)
                                .ok_or_else(|| {
                                    InterpreterError::new(
                                        "borrowed place has no matching interface view",
                                    )
                                })?;
                            Ok(InterfaceCarrier { object, vtable })
                        })
                        .transpose()?;
                    if matches!(ty, mir::Type::NullableInterface(_)) {
                        return Ok(LocalValue::NullableError {
                            interface,
                            value: carrier,
                        });
                    }
                    if let Some(carrier) = carrier {
                        return Ok(LocalValue::Error(carrier));
                    }
                }
                mir::Type::Collection(expected) | mir::Type::NullableCollection(expected) => {
                    if let Some(object) = object {
                        let collection = match &value {
                            LocalValue::Collection(collection) => collection.clone(),
                            _ => self
                                .interface_collections
                                .get(&object)
                                .ok_or_else(|| {
                                    InterpreterError::new(
                                        "borrowed collection source was destroyed",
                                    )
                                })?
                                .clone(),
                        };
                        if collection.ty != expected {
                            return Err(InterpreterError::new(
                                "borrowed place has an incompatible collection view",
                            ));
                        }
                        return Ok(LocalValue::Collection(
                            if matches!(ty, mir::Type::NullableCollection(_)) {
                                CollectionValue::nullable(
                                    expected,
                                    Some(collection.assume_non_null()?),
                                )
                            } else {
                                collection.assume_non_null()?
                            },
                        ));
                    }
                    if matches!(ty, mir::Type::NullableCollection(_)) {
                        return Ok(LocalValue::Collection(CollectionValue::nullable(
                            expected, None,
                        )));
                    }
                }
                _ => {}
            }
        }
        let projected = match (ty, value) {
            (mir::Type::Region(expected), LocalValue::ByteRegion(mut value))
                if expected == value.kind && value.source.is_some() =>
            {
                value.nullable = false;
                LocalValue::ByteRegion(value)
            }
            (mir::Type::NullableRegion(expected), LocalValue::ByteRegion(mut value))
                if expected == value.kind =>
            {
                value.nullable = true;
                LocalValue::ByteRegion(value)
            }
            (
                mir::Type::Scalar(expected),
                LocalValue::NullableScalar {
                    ty,
                    value: Some(value),
                },
            ) if expected == ty => LocalValue::Scalar(value),
            (mir::Type::NullableScalar(expected), LocalValue::Scalar(value))
                if expected == value.ty() =>
            {
                LocalValue::NullableScalar {
                    ty: expected,
                    value: Some(value),
                }
            }
            (mir::Type::String, LocalValue::NullableString(Some(value))) => {
                LocalValue::String(value)
            }
            (mir::Type::NullableString, LocalValue::String(value)) => {
                LocalValue::NullableString(Some(value))
            }
            (mir::Type::Mixed, LocalValue::NullableMixed(Some(value))) => LocalValue::Mixed(value),
            (mir::Type::NullableMixed, LocalValue::Mixed(value)) => {
                LocalValue::NullableMixed(Some(value))
            }
            (
                mir::Type::Function(expected),
                LocalValue::NullableFunction {
                    function_type,
                    value: Some(value),
                },
            ) if expected == function_type => LocalValue::Function(value),
            (mir::Type::NullableFunction(expected), LocalValue::Function(value))
                if expected == value.function_type =>
            {
                LocalValue::NullableFunction {
                    function_type: expected,
                    value: Some(value),
                }
            }
            (
                mir::Type::PayloadEnum(expected),
                LocalValue::NullablePayloadEnum {
                    ty,
                    value: Some(value),
                },
            ) if expected == ty => LocalValue::PayloadEnum(value),
            (mir::Type::NullablePayloadEnum(expected), LocalValue::PayloadEnum(value))
                if expected == value.ty =>
            {
                LocalValue::NullablePayloadEnum {
                    ty: expected,
                    value: Some(value),
                }
            }
            (
                mir::Type::ForeignAggregate(expected),
                LocalValue::NullableForeignAggregate {
                    ty,
                    value: Some(value),
                },
            ) if expected == ty => LocalValue::ForeignAggregate(value),
            (
                mir::Type::NullableForeignAggregate(expected),
                LocalValue::ForeignAggregate(value),
            ) if expected == value.ty => LocalValue::NullableForeignAggregate {
                ty: expected,
                value: Some(value),
            },
            (
                mir::Type::SharedReference(expected),
                LocalValue::NullableSharedReference {
                    control: Some(control),
                    class,
                },
            ) if expected == class => LocalValue::SharedReference { control, class },
            (
                mir::Type::NullableSharedReference(expected),
                LocalValue::SharedReference { control, class },
            ) if expected == class => LocalValue::NullableSharedReference {
                control: Some(control),
                class,
            },
            (
                mir::Type::WeakReference(expected),
                LocalValue::NullableWeakReference {
                    control: Some(control),
                    class,
                },
            ) if expected == class => LocalValue::WeakReference { control, class },
            (
                mir::Type::NullableWeakReference(expected),
                LocalValue::WeakReference { control, class },
            ) if expected == class => LocalValue::NullableWeakReference {
                control: Some(control),
                class,
            },
            (
                mir::Type::WritableSharedReference(expected),
                LocalValue::NullableWritableSharedReference {
                    control: Some(control),
                    payload,
                },
            ) if expected == payload => LocalValue::WritableSharedReference { control, payload },
            (
                mir::Type::NullableWritableSharedReference(expected),
                LocalValue::WritableSharedReference { control, payload },
            ) if expected == payload => LocalValue::NullableWritableSharedReference {
                control: Some(control),
                payload,
            },
            (
                mir::Type::WritableWeakReference(expected),
                LocalValue::NullableWritableWeakReference {
                    control: Some(control),
                    payload,
                },
            ) if expected == payload => LocalValue::WritableWeakReference { control, payload },
            (
                mir::Type::NullableWritableWeakReference(expected),
                LocalValue::WritableWeakReference { control, payload },
            ) if expected == payload => LocalValue::NullableWritableWeakReference {
                control: Some(control),
                payload,
            },
            (
                mir::Type::ReadonlySharedReferenceAccess(expected)
                | mir::Type::WritableSharedReferenceAccess(expected),
                LocalValue::NullableSharedReferenceAccess {
                    control: Some(control),
                    payload,
                    writable,
                },
            ) if expected == payload
                && writable == matches!(ty, mir::Type::WritableSharedReferenceAccess(_)) =>
            {
                LocalValue::SharedReferenceAccess {
                    control,
                    payload,
                    writable,
                }
            }
            (
                mir::Type::NullableReadonlySharedReferenceAccess(expected)
                | mir::Type::NullableWritableSharedReferenceAccess(expected),
                LocalValue::SharedReferenceAccess {
                    control,
                    payload,
                    writable,
                },
            ) if expected == payload
                && writable
                    == matches!(ty, mir::Type::NullableWritableSharedReferenceAccess(_)) =>
            {
                LocalValue::NullableSharedReferenceAccess {
                    control: Some(control),
                    payload,
                    writable,
                }
            }
            _ => {
                return Err(InterpreterError::new(format!(
                    "borrowed place representation {stored_type} does not match its requested view {ty}",
                )));
            }
        };
        Ok(projected)
    }

    fn read_place(&self, place: InterpreterPlace) -> Result<LocalValue, InterpreterError> {
        if let Some(index) = place.payload_projection {
            let projection = self.payload_projections.get(index).ok_or_else(|| {
                InterpreterError::new("borrowed payload projection does not exist")
            })?;
            let source = self.read_place(InterpreterPlace {
                ty: mir::Type::PayloadEnum(projection.ty),
                payload_projection: projection.parent,
                ..place
            })?;
            let LocalValue::PayloadEnum(payload) = source else {
                return Err(InterpreterError::new(
                    "borrowed payload source is not an enum",
                ));
            };
            if payload.case != projection.case
                || payload.moved_fields.get(projection.field) != Some(&false)
            {
                return Err(InterpreterError::new(
                    "borrowed payload field is unavailable",
                ));
            }
            let value = payload
                .fields
                .get(projection.field)
                .cloned()
                .ok_or_else(|| InterpreterError::new("borrowed payload field does not exist"))?;
            return self.project_place_value(value, place.ty);
        }
        let value = match place.storage {
            InterpreterPlaceStorage::Static(id) => self
                .statics
                .get(id.0)
                .cloned()
                .ok_or_else(|| InterpreterError::new("borrowed static source is unavailable")),
            InterpreterPlaceStorage::Absent(ty) => typed_null_value(ty),
            InterpreterPlaceStorage::ReadinessSource { source, class } => {
                if let readiness_set::Source::File(object) = source {
                    if !self.file_owners.contains_key(&object) || !self.heap.contains_key(&object) {
                        return Err(InterpreterError::new(
                            "readiness source owner was destroyed",
                        ));
                    }
                }
                Ok(LocalValue::Class {
                    object: self.readiness_source_home(source),
                    class,
                })
            }
            InterpreterPlaceStorage::RuntimeObject { object, class } => {
                if !self.heap.contains_key(&object) {
                    return Err(InterpreterError::new("a runtime-owned object was destroyed"));
                }
                Ok(LocalValue::Class { object, class })
            }
            InterpreterPlaceStorage::ReadinessMember {
                set, registration, ..
            } => self
                .readiness_member_slot(set, registration)?
                .clone()
                .ok_or_else(|| {
                    InterpreterError::new("borrowed registration source is unavailable")
                }),
            InterpreterPlaceStorage::CollectionElement(id) => {
                let (entries, index) = self.collection_element_storage(id)?;
                let value = entries.borrow().get(index).map(|(_, value)| value.clone());
                value.ok_or_else(|| {
                    InterpreterError::new("borrowed collection element is unavailable")
                })
            }
            InterpreterPlaceStorage::ObjectProperty { object, property } => {
                self.read_object_property(object, property)
            }
            InterpreterPlaceStorage::FrameLocal { frame, local } => self
                .frames
                .iter()
                .find(|candidate| candidate.id == frame)
                .and_then(|frame| frame.locals.get(local.0))
                .and_then(Option::as_ref)
                .cloned()
                .ok_or_else(|| {
                    InterpreterError::new(format!("borrowed source local{} in frame {frame} is unavailable; active frames: {:?}",
                        local.0, self.frames.iter().map(|frame| (frame.id, self.program.functions[frame.function.0].name.as_str())).collect::<Vec<_>>()))
                }),
            InterpreterPlaceStorage::EnvironmentField { environment, field } => {
                if let Some(active) = self
                    .active_closure_fields
                    .get(&(environment, field.0))
                    .copied()
                {
                    return self.read_place(InterpreterPlace {
                        ty: place.ty,
                        ..active
                    });
                }
                let index = self.closure_environment_field_index(environment, field)?;
                match &self
                    .closure_environments
                    .get(&environment)
                    .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?
                    .fields[index]
                {
                    ClosureEnvironmentFieldValue::Borrowed { place, .. } => self.read_place(*place),
                    ClosureEnvironmentFieldValue::Owned(Some(value)) => Ok(value.clone()),
                    ClosureEnvironmentFieldValue::Owned(None) => Err(InterpreterError::new(
                        "closure owned capture was moved before borrowed use",
                    )),
                }
            }
        }?;
        self.project_place_value(value, place.ty)
    }

    fn write_place(
        &mut self,
        place: InterpreterPlace,
        value: LocalValue,
    ) -> Result<LocalValue, InterpreterError> {
        if place.payload_projection.is_some() {
            return Err(InterpreterError::new(
                "readonly payload binding cannot be replaced",
            ));
        }
        if matches!(place.storage, InterpreterPlaceStorage::Absent(_)) {
            return Err(InterpreterError::new(
                "absent readonly borrowed place cannot be written",
            ));
        }
        if let InterpreterPlaceStorage::EnvironmentField { environment, field } = place.storage {
            let origin =
                if let Some(active) = self.active_closure_fields.get(&(environment, field.0)) {
                    Some(*active)
                } else {
                    let index = self.closure_environment_field_index(environment, field)?;
                    match &self
                        .closure_environments
                        .get(&environment)
                        .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?
                        .fields[index]
                    {
                        ClosureEnvironmentFieldValue::Borrowed { place, writable } => {
                            if !writable {
                                return Err(InterpreterError::new(
                                    "readonly closure environment field was written",
                                ));
                            }
                            Some(*place)
                        }
                        ClosureEnvironmentFieldValue::Owned(_) => None,
                    }
                };
            if let Some(origin) = origin {
                return self.write_place(
                    InterpreterPlace {
                        ty: place.ty,
                        ..origin
                    },
                    value,
                );
            }
        }
        let storage_type = self.place_storage_type(place.storage)?;
        let boxed_payload = matches!(storage_type, mir::Type::Mixed | mir::Type::NullableMixed)
            && !matches!(place.ty, mir::Type::Mixed | mir::Type::NullableMixed);
        let value = if boxed_payload {
            let stored = self.read_place(InterpreterPlace {
                ty: storage_type,
                ..place
            })?;
            let value = self.restore_boxed_payload(stored, value, place.ty)?;
            self.project_place_value(LocalValue::Mixed(value), storage_type)?
        } else {
            self.project_place_value(value, storage_type)?
        };
        let old = match place.storage {
            InterpreterPlaceStorage::Static(id) => self
                .statics
                .get_mut(id.0)
                .map(|slot| std::mem::replace(slot, value))
                .ok_or_else(|| InterpreterError::new("borrowed static source is unavailable")),
            InterpreterPlaceStorage::Absent(_) => unreachable!("absent place rejected above"),
            InterpreterPlaceStorage::ReadinessSource { .. } => Err(InterpreterError::new(
                "borrowed readiness source cannot be written",
            )),
            InterpreterPlaceStorage::RuntimeObject { .. } => Err(InterpreterError::new(
                "a runtime-owned object cannot be replaced",
            )),
            InterpreterPlaceStorage::ReadinessMember {
                set, registration, ..
            } => self
                .readiness_member_slot_mut(set, registration)?
                .replace(value)
                .ok_or_else(|| InterpreterError::new("borrowed registration source is empty")),
            InterpreterPlaceStorage::CollectionElement(id) => {
                let (entries, index) = self.collection_element_storage(id)?;
                let old = entries
                    .borrow_mut()
                    .get_mut(index)
                    .map(|(_, slot)| std::mem::replace(slot, value));
                old.ok_or_else(|| {
                    InterpreterError::new("borrowed collection element is unavailable")
                })
            }
            InterpreterPlaceStorage::ObjectProperty { object, property } => self
                .heap
                .get_mut(&object)
                .and_then(|value| value.properties.get_mut(property.index))
                .ok_or_else(|| InterpreterError::new("borrowed property source is unavailable"))?
                .replace(value)
                .ok_or_else(|| InterpreterError::new("borrowed property source is empty")),
            InterpreterPlaceStorage::FrameLocal { frame, local } => self
                .frames
                .iter_mut()
                .find(|candidate| candidate.id == frame)
                .and_then(|frame| frame.locals.get_mut(local.0))
                .ok_or_else(|| {
                    InterpreterError::new("closure capture source place is unavailable")
                })?
                .replace(value)
                .ok_or_else(|| InterpreterError::new("closure capture source place is empty")),
            InterpreterPlaceStorage::EnvironmentField { environment, field } => {
                let index = self.closure_environment_field_index(environment, field)?;
                let environment = self
                    .closure_environments
                    .get_mut(&environment)
                    .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?;
                let ClosureEnvironmentFieldValue::Owned(slot) = &mut environment.fields[index]
                else {
                    unreachable!("borrowed environment field handled above");
                };
                slot.replace(value).ok_or_else(|| {
                    InterpreterError::new("closure owned capture was moved before replacement")
                })
            }
        }?;
        if boxed_payload {
            // Cleanup needs the box's ownership claim, not its borrowed read view.
            Ok(old)
        } else {
            self.project_place_value(old, place.ty)
        }
    }

    fn restore_boxed_payload(
        &self,
        stored: LocalValue,
        value: LocalValue,
        view: mir::Type,
    ) -> Result<MixedValue, InterpreterError> {
        let value = self.project_place_value(value, view)?;
        let owner = Rc::new(Cell::new(1));
        let payload = match (mixed_value_from_local(&stored), value) {
            (Some(MixedValue::Class { .. }), LocalValue::Class { object, class })
            | (
                Some(MixedValue::Class { .. }),
                LocalValue::NullableClass {
                    object: Some(object),
                    class,
                },
            ) => MixedValue::Class {
                object,
                class: self.class_value_type(object, class)?,
                owner,
                payload_owned: true,
            },
            (Some(MixedValue::Interface { interface, .. }), value) => {
                let LocalValue::Error(value) =
                    self.project_place_value(value, mir::Type::Interface(*interface))?
                else {
                    return Err(InterpreterError::new(
                        "boxed interface replacement has no payload",
                    ));
                };
                MixedValue::Interface {
                    value,
                    interface: *interface,
                    owner,
                    payload_owned: true,
                }
            }
            (
                Some(MixedValue::Function {
                    value: previous, ..
                }),
                value,
            ) => {
                let LocalValue::Function(value) =
                    self.project_place_value(value, mir::Type::Function(previous.function_type))?
                else {
                    return Err(InterpreterError::new(
                        "boxed function replacement has no payload",
                    ));
                };
                MixedValue::Function {
                    value,
                    owner,
                    payload_owned: true,
                }
            }
            (
                Some(MixedValue::PayloadEnum {
                    value: previous, ..
                }),
                value,
            ) => {
                let LocalValue::PayloadEnum(value) =
                    self.project_place_value(value, mir::Type::PayloadEnum(previous.ty))?
                else {
                    return Err(InterpreterError::new(
                        "boxed enum replacement has no payload",
                    ));
                };
                MixedValue::PayloadEnum {
                    value: Box::new(value),
                    owner,
                    payload_owned: true,
                }
            }
            _ => {
                return Err(InterpreterError::new(
                    "boxed replacement does not match its payload storage",
                ));
            }
        };
        Ok(payload)
    }

    fn drop_function_value(&mut self, value: FunctionValue) -> Result<(), InterpreterError> {
        if !value.owns_environment {
            return Ok(());
        }
        let Some(environment) = value.environment else {
            return Ok(());
        };
        let Some(mut environment_value) = self.closure_environments.remove(&environment) else {
            return Ok(());
        };
        if environment_value.released {
            return Ok(());
        }
        let layout = self
            .program
            .closure_environment_layouts
            .get(environment_value.layout.0)
            .filter(|candidate| candidate.id == environment_value.layout)
            .ok_or_else(|| InterpreterError::new("closure environment layout does not exist"))?;
        environment_value.released = true;
        let mut drops = Vec::new();
        for logical_index in &layout.logical_release_order {
            let physical_index = layout
                .fields
                .iter()
                .position(|field| field.logical_index == *logical_index)
                .ok_or_else(|| {
                    InterpreterError::new("closure release index has no environment field")
                })?;
            if let Some(ClosureEnvironmentFieldValue::Owned(value)) =
                environment_value.fields.get_mut(physical_index)
            {
                if let Some(value) = value.take() {
                    collect_owned_objects_from_value(value, &mut drops);
                }
            }
        }
        self.active_closure_fields
            .retain(|(candidate, _), _| *candidate != environment);
        for drop in drops.into_iter().rev() {
            self.push_owned_drop_task(drop)?;
        }
        Ok(())
    }

    fn bind_closure_environment(
        &mut self,
        function: &mir::Function,
        environment_local: mir::LocalId,
        bindings: &[(mir::ClosureEnvironmentFieldId, mir::LocalId)],
    ) -> Result<(), InterpreterError> {
        let invocation_mode = function
            .closure
            .as_ref()
            .and_then(|closure| self.program.function_types.get(closure.function_type.0))
            .ok_or_else(|| InterpreterError::new("closure function type does not exist"))?
            .invocation_mode;
        let environment = match read_local(&self.current_frame()?.locals, environment_local)? {
            LocalValue::ClosureEnvironment(Some(environment)) => *environment,
            LocalValue::ClosureEnvironment(None) if bindings.is_empty() => return Ok(()),
            _ => {
                return Err(InterpreterError::new(
                    "closure function received an incompatible hidden environment",
                ));
            }
        };
        let layout_id = self
            .closure_environments
            .get(&environment)
            .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?
            .layout;
        let layout = self
            .program
            .closure_environment_layouts
            .get(layout_id.0)
            .filter(|candidate| candidate.id == layout_id)
            .ok_or_else(|| InterpreterError::new("closure environment layout does not exist"))?
            .clone();
        let frame_id = self.current_frame()?.id;
        let mut values = Vec::with_capacity(bindings.len());
        for (field_id, target) in bindings {
            let index = layout
                .fields
                .iter()
                .position(|field| field.id == *field_id)
                .ok_or_else(|| InterpreterError::new("closure environment field does not exist"))?;
            let borrowed_place = match &self
                .closure_environments
                .get(&environment)
                .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?
                .fields[index]
            {
                ClosureEnvironmentFieldValue::Borrowed { place, .. } => Some(*place),
                ClosureEnvironmentFieldValue::Owned(_) => None,
            };
            let field = &layout.fields[index];
            let binding = field.storage.invocation_binding(invocation_mode);
            let (value, origin, owned) = if let Some(place) = borrowed_place {
                (self.read_place(place)?, place, false)
            } else {
                let environment_value = self
                    .closure_environments
                    .get_mut(&environment)
                    .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?;
                let ClosureEnvironmentFieldValue::Owned(value) =
                    &mut environment_value.fields[index]
                else {
                    unreachable!("borrowed environment field handled above");
                };
                let owned = binding == mir::ClosureEnvironmentStorage::Owned;
                let bound_value = if owned { value.take() } else { value.clone() };
                (
                    bound_value.ok_or_else(|| {
                        InterpreterError::new("closure owned capture was already moved")
                    })?,
                    InterpreterPlace {
                        storage: InterpreterPlaceStorage::EnvironmentField {
                            environment,
                            field: *field_id,
                        },
                        ty: field.ty,
                        payload_projection: None,
                    },
                    owned,
                )
            };
            values.push((*field_id, *target, value, origin, owned));
        }
        for (field, target, value, origin, owned) in values {
            assign_local(
                self.program,
                &function.locals,
                &mut self.current_frame_mut()?.locals,
                target,
                value,
            )?;
            self.current_frame_mut()?.local_origins[target.0] = Some(origin);
            if owned {
                self.active_closure_fields.insert(
                    (environment, field.0),
                    InterpreterPlace {
                        storage: InterpreterPlaceStorage::FrameLocal {
                            frame: frame_id,
                            local: target,
                        },
                        ty: local_in(function, target)?.ty,
                        payload_projection: None,
                    },
                );
            }
        }
        self.current_frame_mut()?.closure_environment = Some(environment);
        Ok(())
    }

    fn sync_closure_frame(
        &mut self,
        frame: &mut CallFrame,
    ) -> Result<Vec<OwnedDrop>, InterpreterError> {
        let function = function_in(self.program, frame.function)?;
        let Some(closure) = &function.closure else {
            return Ok(Vec::new());
        };
        let Some(environment) = frame.closure_environment else {
            return Ok(Vec::new());
        };
        let invocation_mode = self
            .program
            .function_types
            .get(closure.function_type.0)
            .ok_or_else(|| InterpreterError::new("closure function type does not exist"))?
            .invocation_mode;
        let layout_id = closure
            .environment_layout
            .ok_or_else(|| InterpreterError::new("capturing closure has no environment layout"))?;
        let layout = self
            .program
            .closure_environment_layouts
            .get(layout_id.0)
            .filter(|candidate| candidate.id == layout_id)
            .ok_or_else(|| InterpreterError::new("closure environment layout does not exist"))?;
        enum SyncAction {
            Owned {
                index: usize,
                field: mir::ClosureEnvironmentFieldId,
                value: Option<LocalValue>,
            },
        }
        let mut actions = Vec::new();
        for (physical_index, ((field_id, local), field)) in closure
            .capture_locals
            .iter()
            .zip(&layout.fields)
            .enumerate()
        {
            if *field_id != field.id {
                return Err(InterpreterError::new(
                    "closure capture binding disagrees with its environment layout",
                ));
            }
            let slot = frame
                .locals
                .get_mut(local.0)
                .ok_or_else(|| InterpreterError::new("closure capture local does not exist"))?;
            match &self
                .closure_environments
                .get(&environment)
                .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?
                .fields[physical_index]
            {
                ClosureEnvironmentFieldValue::Owned(_)
                    if field.storage.invocation_binding(invocation_mode)
                        == mir::ClosureEnvironmentStorage::Owned =>
                {
                    actions.push(SyncAction::Owned {
                        index: physical_index,
                        field: *field_id,
                        value: slot.take(),
                    })
                }
                ClosureEnvironmentFieldValue::Owned(_)
                | ClosureEnvironmentFieldValue::Borrowed { .. } => {}
            }
        }
        let mut drops = Vec::new();
        for action in actions {
            match action {
                SyncAction::Owned {
                    index,
                    field,
                    value,
                } => {
                    self.active_closure_fields.remove(&(environment, field.0));
                    let environment_value = self
                        .closure_environments
                        .get_mut(&environment)
                        .ok_or_else(|| {
                            InterpreterError::new("closure environment does not exist")
                        })?;
                    let ClosureEnvironmentFieldValue::Owned(slot) =
                        &mut environment_value.fields[index]
                    else {
                        return Err(InterpreterError::new(
                            "closure environment field changed storage kind",
                        ));
                    };
                    *slot = value;
                }
            }
        }
        if !frame.consume_closure_environment {
            return Ok(drops);
        }
        let mut environment_value = self
            .closure_environments
            .remove(&environment)
            .ok_or_else(|| InterpreterError::new("closure environment does not exist"))?;
        environment_value.released = true;
        for logical_index in &layout.logical_release_order {
            let physical_index = layout
                .fields
                .iter()
                .position(|field| field.logical_index == *logical_index)
                .ok_or_else(|| {
                    InterpreterError::new("closure release index has no environment field")
                })?;
            if let Some(ClosureEnvironmentFieldValue::Owned(value)) =
                environment_value.fields.get_mut(physical_index)
            {
                if let Some(value) = value.take() {
                    collect_owned_objects_from_value(value, &mut drops);
                }
            }
        }
        self.active_closure_fields
            .retain(|(candidate, _), _| *candidate != environment);
        Ok(drops)
    }

    fn project_virtual_call_result(
        &self,
        function: mir::FunctionId,
        value: LocalValue,
        expected: mir::Type,
    ) -> Result<LocalValue, InterpreterError> {
        if function_in(self.program, function)?.virtual_slot.is_some() {
            self.project_place_value(value, expected)
        } else {
            Ok(value)
        }
    }

    /// A writable parameter or capture names a place outside its frame, and
    /// the frame keeps a working copy of it. A call that received the same
    /// place may have changed it, so when control returns to the frame the
    /// copy is reloaded from the place, as the native backends reload a
    /// borrowed slot from its home before reading it.
    fn refresh_writable_homes(&mut self) -> Result<(), InterpreterError> {
        let Some(frame) = self.frames.last() else {
            return Ok(());
        };
        let function = function_in(self.program, frame.function)?;
        let captures = function
            .closure
            .iter()
            .flat_map(|closure| closure.capture_locals.iter().map(|(_, local)| *local));
        let mut updates = Vec::new();
        for local in function.params.iter().copied().chain(captures) {
            let Some(origin) = frame.local_origins.get(local.0).copied().flatten() else {
                continue;
            };
            if !function.is_writable_borrowed_place(local)
                || frame.locals.get(local.0).is_none_or(Option::is_none)
            {
                continue;
            }
            let ty = local_in(function, local)?.ty;
            updates.push((local, self.read_place(InterpreterPlace { ty, ..origin })?));
        }
        let frame = self.current_frame_mut()?;
        for (local, value) in updates {
            frame.locals[local.0] = Some(value);
        }
        Ok(())
    }

    fn complete_frame(
        &mut self,
        outcome: FunctionOutcome,
    ) -> Result<StepOutcome, InterpreterError> {
        let mut frame = self
            .frames
            .pop()
            .ok_or_else(|| InterpreterError::new("MIR interpreter has no call frame to return"))?;
        let closure_drops = self.sync_closure_frame(&mut frame)?;
        for drop in closure_drops.into_iter().rev() {
            self.push_owned_drop_task(drop)?;
        }
        self.refresh_writable_homes()?;
        if let Some((result, target)) = frame.indirect_continuation {
            let assignment = match (result, outcome) {
                (Some(result), FunctionOutcome::Value(value)) => Some((result, value)),
                (None, FunctionOutcome::Void) => None,
                (Some(_), FunctionOutcome::Void) => {
                    return Err(InterpreterError::new("indirect value call returned void"));
                }
                (None, FunctionOutcome::Value(_)) => {
                    return Err(InterpreterError::new("indirect void call returned a value"));
                }
                (_, FunctionOutcome::CheckedError(_)) => {
                    return Err(InterpreterError::new(
                        "checked error escaped through an ordinary indirect call",
                    ));
                }
            };
            self.finish_indirect_continuation(target, assignment, frame.returned_place)?;
            return Ok(StepOutcome::Continue);
        }
        if let Some(continuation) = frame.checked_continuation {
            let direct_call = matches!(&continuation, CheckedContinuation::Call { .. });
            let (target, assignment, failed_construction) = match (continuation, outcome) {
                (CheckedContinuation::Register(registration), outcome) => {
                    return self.finish_readiness_registration(registration, outcome);
                }
                (CheckedContinuation::TransferGroup(callback), outcome) => {
                    return self.finish_transfer_callback(callback, outcome);
                }
                (CheckedContinuation::PendingFile(configuration), outcome) => {
                    return self.finish_pending_file_configuration(configuration, outcome);
                }
                (
                    CheckedContinuation::Call {
                        result: Some(result),
                        success,
                        ..
                    },
                    FunctionOutcome::Value(value),
                ) => (success, Some((result, value)), None),
                (
                    CheckedContinuation::Call {
                        result: None,
                        success,
                        ..
                    },
                    FunctionOutcome::Void,
                ) => (success, None, None),
                (
                    CheckedContinuation::Call { error, failure, .. },
                    FunctionOutcome::CheckedError(value),
                ) => (failure, Some((error, LocalValue::Error(value))), None),
                (
                    CheckedContinuation::Indirect {
                        result: Some(result),
                        success,
                        ..
                    },
                    FunctionOutcome::Value(value),
                ) => (success, Some((result, value)), None),
                (
                    CheckedContinuation::Indirect {
                        result: None,
                        success,
                        ..
                    },
                    FunctionOutcome::Void,
                ) => (success, None, None),
                (
                    CheckedContinuation::Indirect { error, failure, .. },
                    FunctionOutcome::CheckedError(value),
                ) => (failure, Some((error, LocalValue::Error(value))), None),
                (
                    CheckedContinuation::Construct {
                        result,
                        success,
                        object,
                        class,
                        ..
                    },
                    FunctionOutcome::Void,
                ) => (
                    success,
                    Some((result, LocalValue::Class { object, class })),
                    None,
                ),
                (
                    CheckedContinuation::Construct {
                        error,
                        failure,
                        object,
                        class,
                        ..
                    },
                    FunctionOutcome::CheckedError(value),
                ) => (
                    failure,
                    Some((error, LocalValue::Error(value))),
                    Some((object, class)),
                ),
                (CheckedContinuation::Call { result: None, .. }, FunctionOutcome::Value(_)) => {
                    return Err(InterpreterError::new("checked void call returned a value"));
                }
                (CheckedContinuation::Indirect { result: None, .. }, FunctionOutcome::Value(_)) => {
                    return Err(InterpreterError::new(
                        "checked indirect void call returned a value",
                    ));
                }
                (
                    CheckedContinuation::Call {
                        result: Some(_), ..
                    },
                    FunctionOutcome::Void,
                ) => {
                    return Err(InterpreterError::new("checked value call returned void"));
                }
                (
                    CheckedContinuation::Indirect {
                        result: Some(_), ..
                    },
                    FunctionOutcome::Void,
                ) => {
                    return Err(InterpreterError::new(
                        "checked indirect value call returned void",
                    ));
                }
                (CheckedContinuation::Construct { .. }, FunctionOutcome::Value(_)) => {
                    return Err(InterpreterError::new(
                        "checked constructor returned a value",
                    ));
                }
            };
            let caller_id = self.current_frame()?.function;
            let caller = function_in(self.program, caller_id)?;
            block_in(caller, target)?;
            if let Some((local, value)) = assignment {
                let value = if direct_call {
                    self.project_virtual_call_result(
                        frame.function,
                        value,
                        local_in(caller, local)?.ty,
                    )?
                } else {
                    value
                };
                self.assign_result_origin(caller, local, frame.returned_place)?;
                let replaced = assign_local(
                    self.program,
                    &caller.locals,
                    &mut self.current_frame_mut()?.locals,
                    local,
                    value,
                )?;
                if replaced.is_some() && local_in(caller, local)?.owned {
                    return Err(InterpreterError::new(
                        "checked call overwrote an occupied owned result local",
                    ));
                }
            }
            let caller = self.current_frame_mut()?;
            caller.block = target;
            caller.statement_index = 0;
            caller.entered_block = false;
            if let Some((object, class)) = failed_construction {
                // The failing constructor phase already cleaned initialized
                // fields and completed ancestors through shared MIR cleanup.
                // Only this allocation owner frees the complete payload.
                caller
                    .tasks
                    .push(EvaluationTask::FreeObject { object, class });
            }
            return Ok(StepOutcome::Continue);
        }
        let Some(expectation) = frame.caller_expectation else {
            return Ok(StepOutcome::EntryReturned(outcome));
        };
        match (expectation, outcome) {
            (ReturnExpectation::Value(expected), FunctionOutcome::Value(value)) => {
                let value = self.project_virtual_call_result(frame.function, value, expected)?;
                if !local_value_matches_type(self.program, expected, &value) {
                    return Err(InterpreterError::new(format!(
                        "MIR scalar call expected {expected}, returned {}",
                        local_value_type(self.program, &value)
                    )));
                }
                self.push_local_value(value)?;
                self.current_frame_mut()?
                    .values
                    .set_place(frame.returned_place);
            }
            (ReturnExpectation::Discard(expected), FunctionOutcome::Value(value)) => {
                let value = self.project_virtual_call_result(frame.function, value, expected)?;
                if !local_value_matches_type(self.program, expected, &value) {
                    return Err(InterpreterError::new(format!(
                        "MIR discarded call expected {expected}, returned {}",
                        local_value_type(self.program, &value)
                    )));
                }
            }
            (ReturnExpectation::Void, FunctionOutcome::Void) => {}
            (
                ReturnExpectation::Value(_) | ReturnExpectation::Discard(_),
                FunctionOutcome::Void,
            ) => {
                return Err(InterpreterError::new(
                    "MIR scalar call returned a void value",
                ));
            }
            (ReturnExpectation::Void, FunctionOutcome::Value(_)) => {
                return Err(InterpreterError::new(
                    "MIR void call returned a scalar value",
                ));
            }
            (_, FunctionOutcome::CheckedError(_)) => {
                return Err(InterpreterError::new(
                    "checked error escaped through an ordinary MIR call",
                ));
            }
        }
        Ok(StepOutcome::Continue)
    }

    fn move_to_block(
        &mut self,
        function: &mir::Function,
        target: mir::BlockId,
    ) -> Result<(), InterpreterError> {
        block_in(function, target)?;
        let frame = self.current_frame_mut()?;
        frame.block = target;
        frame.statement_index = 0;
        frame.entered_block = false;
        Ok(())
    }

    fn finish_checked_io(
        &mut self,
        operation: mir::CheckedIoOperation,
        result: Option<mir::LocalId>,
        error: mir::LocalId,
        success: mir::BlockId,
        failure: mir::BlockId,
        span: Span,
    ) -> Result<StepOutcome, InterpreterError> {
        use crate::compiler_known_io::{IoErrorReason, IoOperation, IoTarget, Utf8InputSource};

        let outcome = match operation {
            mir::CheckedIoOperation::ObserveTransferGroup {
                group,
                wait,
                outcome,
            } => {
                return self.observe_transfer_group(
                    group,
                    wait,
                    outcome,
                    transfer_group::CheckedCall {
                        result,
                        error,
                        success,
                        failure,
                        span,
                    },
                );
            }
            mir::CheckedIoOperation::ResubmitTransfer {
                group,
                key,
                reading,
                offset,
                length,
            } => {
                return self.resubmit_transfer(
                    group,
                    key,
                    reading,
                    [offset, length],
                    transfer_group::CheckedCall {
                        result,
                        error,
                        success,
                        failure,
                        span,
                    },
                );
            }
            mir::CheckedIoOperation::TransferGroupReadRegion { group, key } => {
                self.transfer_group_read_region(group, key)?
            }
            mir::CheckedIoOperation::BeginTransferGroup {
                class,
                set,
                plan,
                deadline,
                cancellation,
            } => {
                return self.begin_transfer_group(
                    class,
                    set,
                    plan,
                    [deadline, cancellation],
                    transfer_group::CheckedCall {
                        result,
                        error,
                        success,
                        failure,
                        span,
                    },
                );
            }
            mir::CheckedIoOperation::TransferPlanKey {
                plan,
                position,
                key,
            } => self.transfer_plan_key(plan, position, key)?,
            mir::CheckedIoOperation::ConfigureTransferPlan {
                class,
                previous,
                key,
                region,
                reading,
            } => self.configure_transfer_plan(class, previous, key, region, reading)?,
            mir::CheckedIoOperation::WatchTransferPlan {
                class,
                previous,
                identity,
                ..
            } => self.watch_transfer_plan(class, previous, identity)?,
            mir::CheckedIoOperation::ResubmitWatch { group, key } => {
                self.resubmit_watch(group, key)?
            }
            mir::CheckedIoOperation::NewReadinessSet { class } => {
                let object = self.next_object;
                self.next_object += 1;
                self.heap
                    .insert(object, ObjectValue::new(class, Vec::new()));
                self.readiness_sets
                    .insert(object, readiness_set::SetOwner::default());
                CheckedIoResult::Success(Some(LocalValue::Class { object, class }))
            }
            mir::CheckedIoOperation::RegisterReadinessStream { set, stream, key } => {
                return self.begin_readiness_registration(
                    readiness_set::Registration::new(
                        set, stream, key, result, error, success, failure,
                    ),
                    span,
                );
            }
            mir::CheckedIoOperation::UnregisterReadinessStream { set, key, .. } => {
                self.unregister_readiness_stream(set, key)?
            }
            mir::CheckedIoOperation::BorrowReadinessStream {
                set,
                key,
                stream_type,
                ..
            } => {
                let (outcome, origin) = self.borrow_readiness_stream(set, key, stream_type)?;
                if let (Some(result), Some(origin)) = (result, origin) {
                    let function =
                        function_in(self.program, self.current_frame()?.function)?.clone();
                    self.assign_result_origin(&function, result, Some(origin))?;
                }
                return self.finish_checked_io_result(outcome, result, error, success, failure);
            }
            mir::CheckedIoOperation::PendingRequestOutcome { request, outcome } => {
                self.pending_request_outcome(request, outcome)?
            }
            mir::CheckedIoOperation::OpenOwnedFile {
                class,
                creation,
                mode,
                ..
            } => self.open_owned_file(class, creation, mode)?,
            mir::CheckedIoOperation::ReadOwnedFile {
                file,
                destination,
                outcome,
            } => self.read_owned_file(file, destination, outcome)?,
            mir::CheckedIoOperation::WriteOwnedFile {
                file,
                source,
                outcome,
            } => self.write_owned_file(file, source, outcome)?,
            mir::CheckedIoOperation::TransferStandardBytes {
                stream,
                region,
                outcome,
            } => {
                return self.transfer_standard_bytes(
                    stream,
                    region,
                    outcome,
                    transfer_group::CheckedCall {
                        result,
                        error,
                        success,
                        failure,
                        span,
                    },
                );
            }
            mir::CheckedIoOperation::PreparePendingFile {
                file,
                request,
                region,
            } => {
                return self.begin_pending_file_configuration(
                    file,
                    request,
                    region,
                    transfer_group::CheckedCall {
                        result,
                        error,
                        success,
                        failure,
                        span,
                    },
                );
            }
            mir::CheckedIoOperation::PreparePendingStandard {
                stream,
                request,
                region,
            } => {
                return self.begin_pending_native_configuration(
                    readiness_set::Source::Standard(stream),
                    request,
                    region,
                    transfer_group::CheckedCall {
                        result,
                        error,
                        success,
                        failure,
                        span,
                    },
                );
            }
            mir::CheckedIoOperation::CloseOwnedFile { file } => self.close_owned_file(file)?,
            mir::CheckedIoOperation::ControlOwnedFile { file, control } => {
                self.control_owned_file(file, control)?
            }
            mir::CheckedIoOperation::Process {
                operation,
                process,
                arguments,
                class,
            } => {
                let outcome =
                    self.process_operation(operation, process, &arguments, class, result)?;
                if let (
                    true,
                    Some(target),
                    CheckedIoResult::Success(Some(LocalValue::Class { object, class })),
                ) = (operation.is_pipe(), result, &outcome)
                {
                    let function =
                        function_in(self.program, self.current_frame()?.function)?.clone();
                    self.assign_result_origin(
                        &function,
                        target,
                        Some(InterpreterPlace {
                            storage: InterpreterPlaceStorage::RuntimeObject {
                                object: *object,
                                class: *class,
                            },
                            ty: mir::Type::Class(*class),
                            payload_projection: None,
                        }),
                    )?;
                }
                outcome
            }
            mir::CheckedIoOperation::ReadLine { .. } => {
                let prompt = self.pop_string()?;
                if !prompt.is_empty() && self.standard_claims[1].is_some() {
                    let outcome = self
                        .standard_access_error(mir::StandardIoStream::Output, IoOperation::Write)?;
                    return self.finish_checked_io_result(outcome, result, error, success, failure);
                }
                if !prompt.is_empty() {
                    self.io_trace.prompt_writes += 1;
                    match self.io_faults.prompt_write {
                        Some(failure) => {
                            let transferred = self.fault_transfer_length(prompt.len())?;
                            if let Some(length) = transferred {
                                self.stdout.extend_from_slice(&prompt.as_bytes()[..length]);
                            }
                            if failure == MirIoWriteFailure::BrokenPipe {
                                return Ok(StepOutcome::CleanExit);
                            }
                            CheckedIoResult::Error(self.allocate_io_error(
                                IoOperation::Write,
                                IoTarget::StandardOutput,
                                self.io_faults.failure_reason.compiler_reason(),
                                self.io_faults.system_code,
                                transferred,
                            )?)
                        }
                        None => {
                            self.stdout.extend_from_slice(prompt.as_bytes());
                            self.io_trace.stdout_flushes += 1;
                            match self.io_faults.stdout_flush {
                                Some(MirIoWriteFailure::BrokenPipe) => {
                                    return Ok(StepOutcome::CleanExit);
                                }
                                Some(MirIoWriteFailure::Other) => {
                                    CheckedIoResult::Error(self.allocate_io_error(
                                        IoOperation::Flush,
                                        IoTarget::StandardOutput,
                                        self.io_faults.failure_reason.compiler_reason(),
                                        self.io_faults.system_code,
                                        None,
                                    )?)
                                }
                                None => self.read_checked_line(span)?,
                            }
                        }
                    }
                } else {
                    self.io_trace.stdout_flushes += 1;
                    match self.io_faults.stdout_flush {
                        Some(MirIoWriteFailure::BrokenPipe) => return Ok(StepOutcome::CleanExit),
                        Some(MirIoWriteFailure::Other) => {
                            CheckedIoResult::Error(self.allocate_io_error(
                                IoOperation::Flush,
                                IoTarget::StandardOutput,
                                self.io_faults.failure_reason.compiler_reason(),
                                self.io_faults.system_code,
                                None,
                            )?)
                        }
                        None => self.read_checked_line(span)?,
                    }
                }
            }
            mir::CheckedIoOperation::ReadFile { bytes, .. } => {
                let path = self.pop_string()?.to_string();
                if path.as_bytes().contains(&0) {
                    CheckedIoResult::Error(self.allocate_io_error(
                        IoOperation::Open,
                        IoTarget::File(path),
                        IoErrorReason::InvalidInput,
                        None,
                        None,
                    )?)
                } else if let Some(contents) = self.files.get(&path).cloned() {
                    if self.io_faults.file_read {
                        let transferred = self.fault_transfer_length(contents.len())?;
                        CheckedIoResult::Error(self.allocate_io_error(
                            IoOperation::Read,
                            IoTarget::File(path),
                            self.io_faults.failure_reason.compiler_reason(),
                            self.io_faults.system_code,
                            transferred,
                        )?)
                    } else if bytes {
                        let collection = self.checked_io_collection_result(result)?;
                        self.push_byte_collection(collection, &contents)?;
                        CheckedIoResult::Success(Some(self.pop_local_value()?))
                    } else {
                        match String::from_utf8(contents) {
                            Ok(value) => {
                                CheckedIoResult::Success(Some(LocalValue::String(value.into())))
                            }
                            Err(error) => {
                                let utf8 = error.utf8_error();
                                CheckedIoResult::Error(self.allocate_invalid_utf8_error(
                                    Utf8InputSource::File(path),
                                    utf8.valid_up_to(),
                                    utf8.error_len(),
                                )?)
                            }
                        }
                    }
                } else {
                    CheckedIoResult::Error(self.allocate_io_error(
                        IoOperation::Open,
                        IoTarget::File(path),
                        IoErrorReason::NotFound,
                        None,
                        None,
                    )?)
                }
            }
            mir::CheckedIoOperation::ReadStdinBytes => {
                if self.standard_claims[0].is_some() {
                    self.standard_access_error(mir::StandardIoStream::Input, IoOperation::Read)?
                } else if self.io_faults.stdin_bytes_read {
                    self.demand_input(host::InputDemand::All);
                    let transferred =
                        self.fault_transfer_length(self.stdin.len() - self.stdin_cursor)?;
                    self.stdin_cursor += transferred.unwrap_or(0);
                    CheckedIoResult::Error(self.allocate_io_error(
                        IoOperation::Read,
                        IoTarget::StandardInput,
                        self.io_faults.failure_reason.compiler_reason(),
                        self.io_faults.system_code,
                        transferred,
                    )?)
                } else {
                    self.demand_input(host::InputDemand::All);
                    let contents = self.stdin[self.stdin_cursor..].to_vec();
                    self.stdin_cursor = self.stdin.len();
                    self.stdin_buffered_end = self.stdin.len();
                    self.stdin_eof_observed = true;
                    let collection = self.checked_io_collection_result(result)?;
                    self.push_byte_collection(collection, &contents)?;
                    CheckedIoResult::Success(Some(self.pop_local_value()?))
                }
            }
            mir::CheckedIoOperation::WriteFile {
                contents, append, ..
            } => {
                let (path, contents) = match contents {
                    mir::IoContents::String(_) | mir::IoContents::Format(_) => {
                        let contents = self.pop_string()?.as_bytes().to_vec();
                        let path = self.pop_string()?.to_string();
                        (path, contents)
                    }
                    mir::IoContents::Bytes(local) => {
                        let path = self.pop_string()?.to_string();
                        (path, self.byte_collection(local)?)
                    }
                };
                if path.as_bytes().contains(&0) {
                    CheckedIoResult::Error(self.allocate_io_error(
                        if append {
                            IoOperation::Append
                        } else {
                            IoOperation::Write
                        },
                        IoTarget::File(path),
                        IoErrorReason::InvalidInput,
                        None,
                        None,
                    )?)
                } else if self.io_faults.file_write {
                    let transferred = self.fault_transfer_length(contents.len())?;
                    let written = &contents[..transferred.unwrap_or(0)];
                    if append {
                        self.files
                            .entry(path.clone())
                            .or_default()
                            .extend_from_slice(written);
                    } else {
                        self.files.insert(path.clone(), written.to_vec());
                    }
                    CheckedIoResult::Error(self.allocate_io_error(
                        if append {
                            IoOperation::Append
                        } else {
                            IoOperation::Write
                        },
                        IoTarget::File(path),
                        self.io_faults.failure_reason.compiler_reason(),
                        self.io_faults.system_code,
                        transferred,
                    )?)
                } else {
                    if append {
                        self.files
                            .entry(path)
                            .or_default()
                            .extend_from_slice(&contents);
                    } else {
                        self.files.insert(path, contents);
                    }
                    CheckedIoResult::Success(None)
                }
            }
            mir::CheckedIoOperation::WriteStream { contents, stderr } => {
                let contents = match contents {
                    mir::IoContents::String(_) | mir::IoContents::Format(_) => {
                        self.pop_string()?.as_bytes().to_vec()
                    }
                    mir::IoContents::Bytes(local) => self.byte_collection(local)?,
                };
                let stream = if stderr {
                    mir::StandardIoStream::Error
                } else {
                    mir::StandardIoStream::Output
                };
                if !contents.is_empty()
                    && self.standard_claims[usize::from(stream.runtime_tag())].is_some()
                {
                    let outcome = self.standard_access_error(stream, IoOperation::Write)?;
                    return self.finish_checked_io_result(outcome, result, error, success, failure);
                }
                let fault = if stderr {
                    self.io_faults.stderr_write
                } else {
                    self.io_faults.stdout_write
                };
                match fault {
                    Some(failure) => {
                        let transferred = self.fault_transfer_length(contents.len())?;
                        if let Some(length) = transferred {
                            if stderr {
                                self.stderr.extend_from_slice(&contents[..length]);
                            } else {
                                self.stdout.extend_from_slice(&contents[..length]);
                            }
                        }
                        if failure == MirIoWriteFailure::BrokenPipe {
                            return Ok(StepOutcome::CleanExit);
                        }
                        CheckedIoResult::Error(self.allocate_io_error(
                            IoOperation::Write,
                            if stderr {
                                IoTarget::StandardError
                            } else {
                                IoTarget::StandardOutput
                            },
                            self.io_faults.failure_reason.compiler_reason(),
                            self.io_faults.system_code,
                            transferred,
                        )?)
                    }
                    None => {
                        if stderr {
                            self.stderr.extend_from_slice(&contents);
                        } else {
                            self.stdout.extend_from_slice(&contents);
                        }
                        CheckedIoResult::Success(None)
                    }
                }
            }
        };

        self.finish_checked_io_result(outcome, result, error, success, failure)
    }

    fn finish_checked_io_result(
        &mut self,
        outcome: CheckedIoResult,
        result: Option<mir::LocalId>,
        error: mir::LocalId,
        success: mir::BlockId,
        failure: mir::BlockId,
    ) -> Result<StepOutcome, InterpreterError> {
        let function_id = self.current_frame()?.function;
        let function = function_in(self.program, function_id)?.clone();
        match outcome {
            CheckedIoResult::Success(value) => {
                match (result, value) {
                    (Some(local), Some(value)) => {
                        let replaced = assign_local(
                            self.program,
                            &function.locals,
                            &mut self.current_frame_mut()?.locals,
                            local,
                            value,
                        )?;
                        if replaced.is_some() && local_in(&function, local)?.owned {
                            return Err(InterpreterError::new(
                                "checked I/O overwrote an occupied owned result local",
                            ));
                        }
                    }
                    (None, None) => {}
                    _ => {
                        return Err(InterpreterError::new(
                            "checked I/O result does not match its MIR result local",
                        ));
                    }
                }
                self.move_to_block(&function, success)?;
            }
            CheckedIoResult::Error(value) => {
                let replaced = assign_local(
                    self.program,
                    &function.locals,
                    &mut self.current_frame_mut()?.locals,
                    error,
                    LocalValue::Error(value),
                )?;
                if replaced.is_some() {
                    return Err(InterpreterError::new(
                        "checked I/O initialized an occupied Error local",
                    ));
                }
                self.move_to_block(&function, failure)?;
            }
            CheckedIoResult::RuntimePanic(event) => {
                return Ok(StepOutcome::RuntimePanic(event));
            }
        }
        Ok(StepOutcome::Continue)
    }

    fn read_checked_line(&mut self, span: Span) -> Result<CheckedIoResult, InterpreterError> {
        use crate::compiler_known_io::{IoOperation, IoTarget, Utf8InputSource};

        if self.standard_claims[0].is_some() {
            return self.standard_access_error(mir::StandardIoStream::Input, IoOperation::Read);
        }

        self.io_trace.stdin_line_reads += 1;
        self.demand_input(host::InputDemand::Line);
        if self.io_faults.stdin_line_read {
            let transferred = self.fault_transfer_length(self.stdin.len() - self.stdin_cursor)?;
            self.stdin_cursor += transferred.unwrap_or(0);
            return Ok(CheckedIoResult::Error(self.allocate_io_error(
                IoOperation::Read,
                IoTarget::StandardInput,
                self.io_faults.failure_reason.compiler_reason(),
                self.io_faults.system_code,
                transferred,
            )?));
        }
        if self.stdin_cursor == self.stdin.len() {
            self.stdin_buffered_end = self.stdin_cursor;
            self.stdin_eof_observed = true;
            return Ok(CheckedIoResult::Success(Some(LocalValue::NullableString(
                None,
            ))));
        }
        let remaining = &self.stdin[self.stdin_cursor..];
        // Supplied virtual input is the same queue used by byte operations.
        // Preparation may consume its prefetched remainder without a raw read.
        self.stdin_buffered_end = self.stdin.len();
        let newline = remaining.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(remaining.len(), |index| index + 1);
        let mut line_length = newline.unwrap_or(remaining.len());
        if line_length != 0 && remaining[line_length - 1] == b'\r' {
            line_length -= 1;
        }
        let bytes = &remaining[..line_length];
        self.stdin_cursor += consumed;
        let line = match core::str::from_utf8(bytes) {
            Ok(line) => line,
            Err(error) => {
                return Ok(CheckedIoResult::Error(self.allocate_invalid_utf8_error(
                    Utf8InputSource::StandardInput,
                    error.valid_up_to(),
                    error.error_len(),
                )?));
            }
        };
        if self.io_faults.line_allocation {
            return Ok(CheckedIoResult::RuntimePanic(RuntimePanicEvent {
                code: "P1206",
                operation_span: span,
                primary_span: span,
                facts: Vec::new(),
                explanation: None,
            }));
        }
        let line = line.to_string();
        Ok(CheckedIoResult::Success(Some(LocalValue::NullableString(
            Some(line.into()),
        ))))
    }

    fn checked_io_collection_result(
        &self,
        result: Option<mir::LocalId>,
    ) -> Result<mir::CollectionTypeId, InterpreterError> {
        let result = result
            .ok_or_else(|| InterpreterError::new("checked byte input has no result local"))?;
        let function = function_in(self.program, self.current_frame()?.function)?;
        match local_in(function, result)?.ty {
            mir::Type::Collection(collection) => Ok(collection),
            _ => Err(InterpreterError::new(
                "checked byte input result is not Bytes",
            )),
        }
    }

    fn allocate_io_error(
        &mut self,
        operation: crate::compiler_known_io::IoOperation,
        target: crate::compiler_known_io::IoTarget,
        reason: crate::compiler_known_io::IoErrorReason,
        system_code: Option<i64>,
        transferred_byte_count: Option<usize>,
    ) -> Result<InterfaceCarrier, InterpreterError> {
        let message = crate::compiler_known_io::io_error_message(operation, &target, reason);
        let operation = self.unit_enum_value(
            crate::compiler_known_io::IO_OPERATION,
            operation.case_name(),
        )?;
        let target = self.payload_enum_value(
            crate::compiler_known_io::IO_TARGET,
            target.case_name(),
            match target {
                crate::compiler_known_io::IoTarget::File(path)
                | crate::compiler_known_io::IoTarget::Process(path)
                | crate::compiler_known_io::IoTarget::ProcessInput(path)
                | crate::compiler_known_io::IoTarget::ProcessOutput(path)
                | crate::compiler_known_io::IoTarget::ProcessErrors(path) => {
                    vec![LocalValue::String(path.into())]
                }
                crate::compiler_known_io::IoTarget::StandardInput
                | crate::compiler_known_io::IoTarget::StandardOutput
                | crate::compiler_known_io::IoTarget::StandardError
                | crate::compiler_known_io::IoTarget::ReadinessSet
                | crate::compiler_known_io::IoTarget::TransferPlan
                | crate::compiler_known_io::IoTarget::TransferGroup => Vec::new(),
            },
        )?;
        let reason = self.unit_enum_value(
            crate::compiler_known_io::IO_ERROR_REASON,
            reason.case_name(),
        )?;
        let system_code = LocalValue::NullableScalar {
            ty: mir::ScalarType::Integer(IntegerType::Int64),
            value: system_code.map(|value| {
                mir::ScalarValue::Integer(
                    IntegerValue::from_i128(IntegerType::Int64, i128::from(value))
                        .expect("i64 is representable as Doria int"),
                )
            }),
        };
        let transferred_byte_count = LocalValue::NullableScalar {
            ty: mir::ScalarType::Integer(IntegerType::Int64),
            value: transferred_byte_count
                .map(|count| {
                    IntegerValue::from_i128(IntegerType::Int64, count as i128)
                        .map(mir::ScalarValue::Integer)
                        .ok_or_else(|| {
                            InterpreterError::new("I/O transfer count exceeds Doria int")
                        })
                })
                .transpose()?,
        };
        self.allocate_error_object(
            crate::compiler_known_io::IO_ERROR,
            vec![
                ("message", LocalValue::String(message.into())),
                ("operation", operation),
                ("target", target),
                ("reason", reason),
                ("systemCode", system_code),
                ("transferredByteCount", transferred_byte_count),
            ],
        )
    }

    fn fault_transfer_length(&self, available: usize) -> Result<Option<usize>, InterpreterError> {
        let transferred = self.io_faults.transferred_byte_count;
        if transferred.is_some_and(|count| count > available) {
            return Err(InterpreterError::new(
                "injected I/O transfer count exceeds available bytes",
            ));
        }
        Ok(transferred)
    }

    fn allocate_invalid_utf8_error(
        &mut self,
        source: crate::compiler_known_io::Utf8InputSource,
        valid_byte_count: usize,
        invalid_byte_count: Option<usize>,
    ) -> Result<InterfaceCarrier, InterpreterError> {
        let message = crate::compiler_known_io::invalid_utf8_message(
            &source,
            valid_byte_count,
            invalid_byte_count,
        );
        let source = self.payload_enum_value(
            crate::compiler_known_io::UTF8_INPUT_SOURCE,
            source.case_name(),
            match source {
                crate::compiler_known_io::Utf8InputSource::File(path) => {
                    vec![LocalValue::String(path.into())]
                }
                crate::compiler_known_io::Utf8InputSource::StandardInput => Vec::new(),
            },
        )?;
        let valid_byte_count = LocalValue::Scalar(mir::ScalarValue::Integer(
            IntegerValue::from_i128(IntegerType::Int64, valid_byte_count as i128)
                .ok_or_else(|| InterpreterError::new("UTF-8 byte count exceeds Doria int"))?,
        ));
        let invalid_byte_count = LocalValue::NullableScalar {
            ty: mir::ScalarType::Integer(IntegerType::Int64),
            value: invalid_byte_count
                .map(|value| {
                    IntegerValue::from_i128(IntegerType::Int64, value as i128)
                        .map(mir::ScalarValue::Integer)
                        .ok_or_else(|| {
                            InterpreterError::new("UTF-8 sequence length exceeds Doria int")
                        })
                })
                .transpose()?,
        };
        self.allocate_error_object(
            crate::compiler_known_io::INVALID_UTF8_ERROR,
            vec![
                ("message", LocalValue::String(message.into())),
                ("source", source),
                ("validByteCount", valid_byte_count),
                ("invalidByteCount", invalid_byte_count),
            ],
        )
    }

    fn unit_enum_value(
        &self,
        type_name: &str,
        case_name: &str,
    ) -> Result<LocalValue, InterpreterError> {
        let definition = self
            .program
            .enums
            .iter()
            .find(|definition| definition.name == type_name)
            .ok_or_else(|| InterpreterError::new(format!("MIR enum `{type_name}` is missing")))?;
        let case = definition
            .cases
            .iter()
            .find(|case| case.name == case_name)
            .ok_or_else(|| {
                InterpreterError::new(format!("MIR enum `{type_name}` has no `{case_name}` case"))
            })?;
        if !case.payload.is_empty() {
            return Err(InterpreterError::new(format!(
                "MIR enum `{type_name}::{case_name}` is not a unit case"
            )));
        }
        Ok(LocalValue::Scalar(mir::ScalarValue::Enum(
            crate::enums::EnumValue {
                enum_id: definition.id,
                case_id: case.id,
            },
        )))
    }

    fn payload_enum_value(
        &self,
        type_name: &str,
        case_name: &str,
        fields: Vec<LocalValue>,
    ) -> Result<LocalValue, InterpreterError> {
        let definition = self
            .program
            .enums
            .iter()
            .find(|definition| definition.name == type_name)
            .ok_or_else(|| InterpreterError::new(format!("MIR enum `{type_name}` is missing")))?;
        let case = definition
            .cases
            .iter()
            .find(|case| case.name == case_name)
            .ok_or_else(|| {
                InterpreterError::new(format!("MIR enum `{type_name}` has no `{case_name}` case"))
            })?;
        if case.payload.len() != fields.len() {
            return Err(InterpreterError::new(format!(
                "MIR enum `{type_name}::{case_name}` expects {} field(s), got {}",
                case.payload.len(),
                fields.len()
            )));
        }
        let ty = definition.payload_type().ok_or_else(|| {
            InterpreterError::new(format!("MIR enum `{type_name}` has no payload layout"))
        })?;
        Ok(LocalValue::PayloadEnum(PayloadEnumValue {
            ty,
            case: case.id,
            fields,
            moved_fields: vec![false; case.payload.len()],
        }))
    }

    fn allocate_error_object(
        &mut self,
        type_name: &str,
        properties: Vec<(&str, LocalValue)>,
    ) -> Result<InterfaceCarrier, InterpreterError> {
        let descriptor = self
            .program
            .error_descriptors
            .iter()
            .find(|descriptor| descriptor.type_name == type_name)
            .ok_or_else(|| {
                InterpreterError::new(format!("MIR Error descriptor `{type_name}` is missing"))
            })?
            .clone();
        let class = self
            .program
            .classes
            .get(descriptor.class.0)
            .ok_or_else(|| InterpreterError::new("MIR Error class is missing"))?;
        let mut slots = vec![None; class.properties.len()];
        for (name, value) in properties {
            let property = class
                .properties
                .iter()
                .find(|property| property.name == name)
                .ok_or_else(|| {
                    InterpreterError::new(format!(
                        "MIR Error `{type_name}` has no `{name}` property"
                    ))
                })?;
            if local_value_type(self.program, &value) != property.ty {
                return Err(InterpreterError::new(format!(
                    "MIR Error `{type_name}` property `{name}` expects {}, got {}",
                    property.ty,
                    local_value_type(self.program, &value)
                )));
            }
            slots[property.id.index] = Some(value);
        }
        if slots.iter().any(Option::is_none) {
            return Err(InterpreterError::new(format!(
                "MIR Error `{type_name}` was not fully initialized"
            )));
        }
        let object = self.next_object;
        self.next_object += 1;
        self.heap
            .insert(object, ObjectValue::new(descriptor.class, slots));
        Ok(InterfaceCarrier {
            object,
            vtable: self
                .program
                .interface_vtable(
                    mir::ImplementingType::Class(descriptor.class),
                    mir::InterfaceTypeId::ERROR,
                )
                .ok_or_else(|| {
                    InterpreterError::new("compiler-known Error has no interface vtable")
                })?,
        })
    }

    fn take_call_arguments(&mut self, count: usize) -> Result<Vec<LocalValue>, InterpreterError> {
        let frame = self.current_frame_mut()?;
        if frame.values.len() < count {
            return Err(InterpreterError::new(
                "MIR call argument evaluation produced too few values",
            ));
        }
        let start = frame.values.len() - count;
        frame
            .values
            .drain(start..)
            .map(|value| match value {
                EvaluationValue::ByteRegion(value) => Ok(LocalValue::ByteRegion(value)),
                EvaluationValue::Scalar(value) => Ok(LocalValue::Scalar(value)),
                EvaluationValue::String(value) => Ok(LocalValue::String(value)),
                EvaluationValue::Mixed(value) => Ok(LocalValue::Mixed(value)),
                EvaluationValue::NullableScalar { ty, value } => {
                    Ok(LocalValue::NullableScalar { ty, value })
                }
                EvaluationValue::NullableString(value) => Ok(LocalValue::NullableString(value)),
                EvaluationValue::NullableMixed(value) => Ok(LocalValue::NullableMixed(value)),
                EvaluationValue::Error(value) => Ok(LocalValue::Error(value)),
                EvaluationValue::NullableError { interface, value } => {
                    Ok(LocalValue::NullableError { interface, value })
                }
                EvaluationValue::Class { object, class } => Ok(LocalValue::Class { object, class }),
                EvaluationValue::NullableClass { object, class } => {
                    Ok(LocalValue::NullableClass { object, class })
                }
                EvaluationValue::SharedReference { control, class } => {
                    Ok(LocalValue::SharedReference { control, class })
                }
                EvaluationValue::WeakReference { control, class } => {
                    Ok(LocalValue::WeakReference { control, class })
                }
                EvaluationValue::NullableSharedReference { control, class } => {
                    Ok(LocalValue::NullableSharedReference { control, class })
                }
                EvaluationValue::NullableWeakReference { control, class } => {
                    Ok(LocalValue::NullableWeakReference { control, class })
                }
                EvaluationValue::WritableSharedReference { control, payload } => {
                    Ok(LocalValue::WritableSharedReference { control, payload })
                }
                EvaluationValue::WritableWeakReference { control, payload } => {
                    Ok(LocalValue::WritableWeakReference { control, payload })
                }
                EvaluationValue::NullableWritableSharedReference { control, payload } => {
                    Ok(LocalValue::NullableWritableSharedReference { control, payload })
                }
                EvaluationValue::NullableWritableWeakReference { control, payload } => {
                    Ok(LocalValue::NullableWritableWeakReference { control, payload })
                }
                EvaluationValue::SharedReferenceAccess {
                    control,
                    payload,
                    writable,
                } => Ok(LocalValue::SharedReferenceAccess {
                    control,
                    payload,
                    writable,
                }),
                EvaluationValue::NullableSharedReferenceAccess {
                    control,
                    payload,
                    writable,
                } => Ok(LocalValue::NullableSharedReferenceAccess {
                    control,
                    payload,
                    writable,
                }),
                EvaluationValue::Collection(value) => Ok(LocalValue::Collection(value)),
                EvaluationValue::PayloadEnum(value) => Ok(LocalValue::PayloadEnum(value)),
                EvaluationValue::NullablePayloadEnum { ty, value } => {
                    Ok(LocalValue::NullablePayloadEnum { ty, value })
                }
                EvaluationValue::ForeignAggregate(value) => Ok(LocalValue::ForeignAggregate(value)),
                EvaluationValue::NullableForeignAggregate { ty, value } => {
                    Ok(LocalValue::NullableForeignAggregate { ty, value })
                }
                EvaluationValue::Function(value) => Ok(LocalValue::Function(value)),
                EvaluationValue::NullableFunction {
                    function_type,
                    value,
                } => Ok(LocalValue::NullableFunction {
                    function_type,
                    value,
                }),
                EvaluationValue::ClosureEnvironment(value) => {
                    Ok(LocalValue::ClosureEnvironment(value))
                }
            })
            .collect()
    }

    fn push_scalar(&mut self, value: mir::ScalarValue) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::Scalar(value));
        Ok(())
    }

    fn pop_scalar(&mut self) -> Result<mir::ScalarValue, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::ByteRegion(_)) => Err(InterpreterError::new(
                "MIR byte region was used as a scalar",
            )),
            Some(EvaluationValue::Scalar(value)) => Ok(value),
            Some(EvaluationValue::String(_)) => Err(InterpreterError::new(
                "MIR scalar evaluation produced a string",
            )),
            Some(EvaluationValue::Mixed(_)) | Some(EvaluationValue::NullableMixed(_)) => Err(
                InterpreterError::new("MIR scalar evaluation produced a mixed value"),
            ),
            Some(EvaluationValue::Error(_)) | Some(EvaluationValue::NullableError { .. }) => Err(
                InterpreterError::new("MIR scalar evaluation produced an Error value"),
            ),
            Some(EvaluationValue::NullableString(_)) => Err(InterpreterError::new(
                "MIR scalar evaluation produced a nullable string",
            )),
            Some(EvaluationValue::NullableScalar { .. })
            | Some(EvaluationValue::NullableClass { .. }) => Err(InterpreterError::new(
                "MIR scalar evaluation produced a nullable value",
            )),
            Some(EvaluationValue::Class { .. }) => Err(InterpreterError::new(
                "MIR scalar evaluation produced a class",
            )),
            Some(EvaluationValue::SharedReference { .. })
            | Some(EvaluationValue::WeakReference { .. })
            | Some(EvaluationValue::NullableSharedReference { .. })
            | Some(EvaluationValue::NullableWeakReference { .. })
            | Some(EvaluationValue::WritableSharedReference { .. })
            | Some(EvaluationValue::WritableWeakReference { .. })
            | Some(EvaluationValue::NullableWritableSharedReference { .. })
            | Some(EvaluationValue::NullableWritableWeakReference { .. })
            | Some(EvaluationValue::SharedReferenceAccess { .. })
            | Some(EvaluationValue::NullableSharedReferenceAccess { .. }) => Err(
                InterpreterError::new("MIR scalar evaluation produced a shared handle"),
            ),
            Some(EvaluationValue::Collection(_)) => Err(InterpreterError::new(
                "MIR scalar evaluation produced a collection",
            )),
            Some(
                EvaluationValue::PayloadEnum(_)
                | EvaluationValue::NullablePayloadEnum { .. }
                | EvaluationValue::ForeignAggregate(_)
                | EvaluationValue::NullableForeignAggregate { .. },
            ) => Err(InterpreterError::new(
                "MIR scalar evaluation produced a payload enum",
            )),
            Some(EvaluationValue::Function(_) | EvaluationValue::NullableFunction { .. }) => Err(
                InterpreterError::new("MIR scalar evaluation produced a function value"),
            ),
            Some(EvaluationValue::ClosureEnvironment(_)) => Err(InterpreterError::new(
                "MIR scalar evaluation produced a closure environment",
            )),
            None => Err(InterpreterError::new(
                "MIR scalar evaluation produced no value",
            )),
        }
    }

    fn push_string(&mut self, value: impl Into<SharedString>) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::String(value.into()));
        Ok(())
    }

    fn pop_string(&mut self) -> Result<SharedString, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::ByteRegion(_)) => Err(InterpreterError::new(
                "MIR byte region was used as a string",
            )),
            Some(EvaluationValue::String(value)) => Ok(value),
            Some(EvaluationValue::Scalar(_)) => Err(InterpreterError::new(
                "MIR string evaluation produced a scalar",
            )),
            Some(EvaluationValue::Mixed(_)) | Some(EvaluationValue::NullableMixed(_)) => Err(
                InterpreterError::new("MIR string evaluation produced a mixed value"),
            ),
            Some(EvaluationValue::Error(_)) | Some(EvaluationValue::NullableError { .. }) => Err(
                InterpreterError::new("MIR string evaluation produced an Error value"),
            ),
            Some(EvaluationValue::NullableString(_)) => Err(InterpreterError::new(
                "MIR string evaluation produced a nullable string",
            )),
            Some(EvaluationValue::NullableScalar { .. })
            | Some(EvaluationValue::NullableClass { .. }) => Err(InterpreterError::new(
                "MIR string evaluation produced a nullable value",
            )),
            Some(EvaluationValue::Class { .. }) => Err(InterpreterError::new(
                "MIR string evaluation produced a class",
            )),
            Some(EvaluationValue::SharedReference { .. })
            | Some(EvaluationValue::WeakReference { .. })
            | Some(EvaluationValue::NullableSharedReference { .. })
            | Some(EvaluationValue::NullableWeakReference { .. })
            | Some(EvaluationValue::WritableSharedReference { .. })
            | Some(EvaluationValue::WritableWeakReference { .. })
            | Some(EvaluationValue::NullableWritableSharedReference { .. })
            | Some(EvaluationValue::NullableWritableWeakReference { .. })
            | Some(EvaluationValue::SharedReferenceAccess { .. })
            | Some(EvaluationValue::NullableSharedReferenceAccess { .. }) => Err(
                InterpreterError::new("MIR string evaluation produced a shared handle"),
            ),
            Some(EvaluationValue::Collection(_)) => Err(InterpreterError::new(
                "MIR string evaluation produced a collection",
            )),
            Some(
                EvaluationValue::PayloadEnum(_)
                | EvaluationValue::NullablePayloadEnum { .. }
                | EvaluationValue::ForeignAggregate(_)
                | EvaluationValue::NullableForeignAggregate { .. },
            ) => Err(InterpreterError::new(
                "MIR string evaluation produced a payload enum",
            )),
            Some(EvaluationValue::Function(_) | EvaluationValue::NullableFunction { .. }) => Err(
                InterpreterError::new("MIR string evaluation produced a function value"),
            ),
            Some(EvaluationValue::ClosureEnvironment(_)) => Err(InterpreterError::new(
                "MIR string evaluation produced a closure environment",
            )),
            None => Err(InterpreterError::new(
                "MIR string evaluation produced no value",
            )),
        }
    }

    fn push_nullable_string(
        &mut self,
        value: Option<SharedString>,
    ) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::NullableString(value));
        Ok(())
    }

    fn push_error(&mut self, value: InterfaceCarrier) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::Error(value));
        Ok(())
    }

    fn pop_error(&mut self) -> Result<InterfaceCarrier, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::Error(value)) => Ok(value),
            Some(_) => Err(InterpreterError::new(
                "MIR Error evaluation produced another value type",
            )),
            None => Err(InterpreterError::new(
                "MIR Error evaluation produced no value",
            )),
        }
    }

    fn push_nullable_error(
        &mut self,
        interface: mir::InterfaceTypeId,
        value: Option<InterfaceCarrier>,
    ) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::NullableError { interface, value });
        Ok(())
    }

    fn pop_nullable_error(&mut self) -> Result<Option<InterfaceCarrier>, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableError { value, .. }) => Ok(value),
            Some(_) => Err(InterpreterError::new(
                "MIR nullable Error evaluation produced another value type",
            )),
            None => Err(InterpreterError::new(
                "MIR nullable Error evaluation produced no value",
            )),
        }
    }

    fn push_mixed(&mut self, value: MixedValue) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::Mixed(value));
        Ok(())
    }

    fn push_nullable_mixed(&mut self, value: Option<MixedValue>) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::NullableMixed(value));
        Ok(())
    }

    fn pop_nullable_mixed(&mut self) -> Result<Option<MixedValue>, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableMixed(value)) => Ok(value),
            Some(_) => Err(InterpreterError::new(
                "MIR nullable-mixed evaluation produced another value type",
            )),
            None => Err(InterpreterError::new(
                "MIR nullable-mixed evaluation produced no value",
            )),
        }
    }

    fn pop_nullable_string(&mut self) -> Result<Option<SharedString>, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableString(value)) => Ok(value),
            Some(_) => Err(InterpreterError::new(
                "MIR nullable-string evaluation produced another value type",
            )),
            None => Err(InterpreterError::new(
                "MIR nullable-string evaluation produced no value",
            )),
        }
    }

    fn push_nullable_scalar(
        &mut self,
        ty: mir::ScalarType,
        value: Option<mir::ScalarValue>,
    ) -> Result<(), InterpreterError> {
        if value.is_some_and(|value| value.ty() != ty) {
            return Err(InterpreterError::new(
                "nullable scalar payload type mismatch",
            ));
        }
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::NullableScalar { ty, value });
        Ok(())
    }

    fn pop_nullable_scalar(
        &mut self,
    ) -> Result<(mir::ScalarType, Option<mir::ScalarValue>), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableScalar { ty, value }) => Ok((ty, value)),
            Some(_) => Err(InterpreterError::new(
                "nullable scalar produced another value type",
            )),
            None => Err(InterpreterError::new("nullable scalar produced no value")),
        }
    }

    fn push_nullable_class(
        &mut self,
        class: crate::class_layout::ClassId,
        object: Option<usize>,
    ) -> Result<(), InterpreterError> {
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::NullableClass { object, class });
        Ok(())
    }

    fn pop_nullable_class(
        &mut self,
    ) -> Result<(crate::class_layout::ClassId, Option<usize>), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableClass { object, class }) => Ok((class, object)),
            Some(_) => Err(InterpreterError::new(
                "nullable class produced another value type",
            )),
            None => Err(InterpreterError::new("nullable class produced no value")),
        }
    }

    fn pop_nullable_shared_reference(
        &mut self,
    ) -> Result<(mir::SharedPayload, Option<SharedControl>), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableSharedReference { control, class }) => {
                Ok((class, control))
            }
            Some(_) => Err(InterpreterError::new(
                "nullable shared reference produced another value type",
            )),
            None => Err(InterpreterError::new(
                "nullable shared reference produced no value",
            )),
        }
    }

    fn pop_nullable_weak_reference(
        &mut self,
    ) -> Result<(mir::SharedPayload, Option<SharedControl>), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableWeakReference { control, class }) => Ok((class, control)),
            Some(_) => Err(InterpreterError::new(
                "nullable weak reference produced another value type",
            )),
            None => Err(InterpreterError::new(
                "nullable weak reference produced no value",
            )),
        }
    }

    fn pop_writable_shared_reference(
        &mut self,
    ) -> Result<(WritableSharedControl, mir::SharedPayload), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::WritableSharedReference { control, payload }) => {
                Ok((control, payload))
            }
            Some(_) => Err(InterpreterError::new(
                "writable shared reference produced another value type",
            )),
            None => Err(InterpreterError::new(
                "writable shared reference produced no value",
            )),
        }
    }

    fn pop_writable_weak_reference(
        &mut self,
    ) -> Result<(WritableSharedControl, mir::SharedPayload), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::WritableWeakReference { control, payload }) => {
                Ok((control, payload))
            }
            Some(_) => Err(InterpreterError::new(
                "writable weak reference produced another value type",
            )),
            None => Err(InterpreterError::new(
                "writable weak reference produced no value",
            )),
        }
    }

    fn pop_nullable_writable_shared_reference(
        &mut self,
    ) -> Result<(Option<WritableSharedControl>, mir::SharedPayload), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableWritableSharedReference { control, payload }) => {
                Ok((control, payload))
            }
            Some(_) => Err(InterpreterError::new(
                "nullable writable shared reference produced another value type",
            )),
            None => Err(InterpreterError::new(
                "nullable writable shared reference produced no value",
            )),
        }
    }

    fn pop_nullable_writable_weak_reference(
        &mut self,
    ) -> Result<(Option<WritableSharedControl>, mir::SharedPayload), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullableWritableWeakReference { control, payload }) => {
                Ok((control, payload))
            }
            Some(_) => Err(InterpreterError::new(
                "nullable writable weak reference produced another value type",
            )),
            None => Err(InterpreterError::new(
                "nullable writable weak reference produced no value",
            )),
        }
    }

    fn push_null(&mut self, ty: mir::Type) -> Result<(), InterpreterError> {
        self.push_local_value(typed_null_value(ty)?)
    }

    fn push_nullable_from_value(
        &mut self,
        nullable: mir::Type,
        value: LocalValue,
    ) -> Result<(), InterpreterError> {
        match (nullable, value) {
            (mir::Type::NullableScalar(ty), LocalValue::Scalar(value)) if value.ty() == ty => {
                self.push_nullable_scalar(ty, Some(value))
            }
            (mir::Type::NullableScalar(expected), LocalValue::NullableScalar { ty, value })
                if expected == ty =>
            {
                self.push_nullable_scalar(ty, value)
            }
            (mir::Type::NullableString, LocalValue::String(value)) => {
                self.push_nullable_string(Some(value))
            }
            (mir::Type::NullableString, LocalValue::NullableString(value)) => {
                self.push_nullable_string(value)
            }
            (mir::Type::NullableMixed, LocalValue::Mixed(value)) => {
                self.push_nullable_mixed(Some(value))
            }
            (mir::Type::NullableMixed, LocalValue::NullableMixed(value)) => {
                self.push_nullable_mixed(value)
            }
            (mir::Type::NullableInterface(interface), LocalValue::Error(value)) => {
                self.push_nullable_error(interface, Some(value))
            }
            (mir::Type::NullableInterface(_), LocalValue::NullableError { interface, value }) => {
                self.push_nullable_error(interface, value)
            }
            (mir::Type::NullableClass(expected), LocalValue::Class { object, class })
                if expected == class =>
            {
                self.push_nullable_class(class, Some(object))
            }
            (mir::Type::NullableClass(expected), LocalValue::NullableClass { object, class })
                if expected == class =>
            {
                self.push_nullable_class(class, object)
            }
            (
                mir::Type::NullableSharedReference(expected),
                LocalValue::SharedReference { control, class },
            ) if expected == class => {
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableSharedReference {
                        control: Some(control),
                        class,
                    });
                Ok(())
            }
            (
                mir::Type::NullableWeakReference(expected),
                LocalValue::WeakReference { control, class },
            ) if expected == class => {
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::NullableWeakReference {
                        control: Some(control),
                        class,
                    });
                Ok(())
            }
            (
                mir::Type::NullableWritableSharedReference(expected),
                LocalValue::WritableSharedReference { control, payload },
            ) if expected == payload => {
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableSharedReference {
                        control: Some(control),
                        payload,
                    },
                );
                Ok(())
            }
            (
                mir::Type::NullableWritableWeakReference(expected),
                LocalValue::WritableWeakReference { control, payload },
            ) if expected == payload => {
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableWritableWeakReference {
                        control: Some(control),
                        payload,
                    },
                );
                Ok(())
            }
            (
                mir::Type::NullableReadonlySharedReferenceAccess(expected),
                LocalValue::SharedReferenceAccess {
                    control,
                    payload,
                    writable: false,
                },
            )
            | (
                mir::Type::NullableWritableSharedReferenceAccess(expected),
                LocalValue::SharedReferenceAccess {
                    control,
                    payload,
                    writable: true,
                },
            ) if expected == payload => {
                self.current_frame_mut()?.values.push(
                    EvaluationValue::NullableSharedReferenceAccess {
                        control: Some(control),
                        payload,
                        writable: matches!(
                            nullable,
                            mir::Type::NullableWritableSharedReferenceAccess(_)
                        ),
                    },
                );
                Ok(())
            }
            _ => Err(InterpreterError::new(
                "cannot wrap value in requested nullable type",
            )),
        }
    }

    fn take_evaluation_values(
        &mut self,
        count: usize,
    ) -> Result<Vec<EvaluationValue>, InterpreterError> {
        let frame = self.current_frame_mut()?;
        if frame.values.len() < count {
            return Err(InterpreterError::new(
                "MIR format evaluation produced too few values",
            ));
        }
        Ok(frame.values.drain(frame.values.len() - count..).collect())
    }

    fn pop_local_value(&mut self) -> Result<LocalValue, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::ByteRegion(value)) => Ok(LocalValue::ByteRegion(value)),
            Some(EvaluationValue::Scalar(value)) => Ok(LocalValue::Scalar(value)),
            Some(EvaluationValue::String(value)) => Ok(LocalValue::String(value)),
            Some(EvaluationValue::Mixed(value)) => Ok(LocalValue::Mixed(value)),
            Some(EvaluationValue::NullableScalar { ty, value }) => {
                Ok(LocalValue::NullableScalar { ty, value })
            }
            Some(EvaluationValue::NullableString(value)) => Ok(LocalValue::NullableString(value)),
            Some(EvaluationValue::NullableMixed(value)) => Ok(LocalValue::NullableMixed(value)),
            Some(EvaluationValue::Error(value)) => Ok(LocalValue::Error(value)),
            Some(EvaluationValue::NullableError { interface, value }) => {
                Ok(LocalValue::NullableError { interface, value })
            }
            Some(EvaluationValue::Class { object, class }) => {
                Ok(LocalValue::Class { object, class })
            }
            Some(EvaluationValue::NullableClass { object, class }) => {
                Ok(LocalValue::NullableClass { object, class })
            }
            Some(EvaluationValue::SharedReference { control, class }) => {
                Ok(LocalValue::SharedReference { control, class })
            }
            Some(EvaluationValue::WeakReference { control, class }) => {
                Ok(LocalValue::WeakReference { control, class })
            }
            Some(EvaluationValue::NullableSharedReference { control, class }) => {
                Ok(LocalValue::NullableSharedReference { control, class })
            }
            Some(EvaluationValue::NullableWeakReference { control, class }) => {
                Ok(LocalValue::NullableWeakReference { control, class })
            }
            Some(EvaluationValue::WritableSharedReference { control, payload }) => {
                Ok(LocalValue::WritableSharedReference { control, payload })
            }
            Some(EvaluationValue::WritableWeakReference { control, payload }) => {
                Ok(LocalValue::WritableWeakReference { control, payload })
            }
            Some(EvaluationValue::NullableWritableSharedReference { control, payload }) => {
                Ok(LocalValue::NullableWritableSharedReference { control, payload })
            }
            Some(EvaluationValue::NullableWritableWeakReference { control, payload }) => {
                Ok(LocalValue::NullableWritableWeakReference { control, payload })
            }
            Some(EvaluationValue::SharedReferenceAccess {
                control,
                payload,
                writable,
            }) => Ok(LocalValue::SharedReferenceAccess {
                control,
                payload,
                writable,
            }),
            Some(EvaluationValue::NullableSharedReferenceAccess {
                control,
                payload,
                writable,
            }) => Ok(LocalValue::NullableSharedReferenceAccess {
                control,
                payload,
                writable,
            }),
            Some(EvaluationValue::Collection(value)) => Ok(LocalValue::Collection(value)),
            Some(EvaluationValue::PayloadEnum(value)) => Ok(LocalValue::PayloadEnum(value)),
            Some(EvaluationValue::NullablePayloadEnum { ty, value }) => {
                Ok(LocalValue::NullablePayloadEnum { ty, value })
            }
            Some(EvaluationValue::ForeignAggregate(value)) => {
                Ok(LocalValue::ForeignAggregate(value))
            }
            Some(EvaluationValue::NullableForeignAggregate { ty, value }) => {
                Ok(LocalValue::NullableForeignAggregate { ty, value })
            }
            Some(EvaluationValue::Function(value)) => Ok(LocalValue::Function(value)),
            Some(EvaluationValue::NullableFunction {
                function_type,
                value,
            }) => Ok(LocalValue::NullableFunction {
                function_type,
                value,
            }),
            Some(EvaluationValue::ClosureEnvironment(value)) => {
                Ok(LocalValue::ClosureEnvironment(value))
            }
            None => Err(InterpreterError::new("MIR evaluation produced no value")),
        }
    }

    fn pop_collection_value(&mut self) -> Result<CollectionValue, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::Collection(value)) => Ok(value),
            Some(_) => Err(InterpreterError::new(
                "MIR collection evaluation produced another value type",
            )),
            None => Err(InterpreterError::new(
                "MIR collection evaluation produced no value",
            )),
        }
    }

    fn pop_payload_enum(&mut self) -> Result<PayloadEnumValue, InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::PayloadEnum(value)) => Ok(value),
            Some(_) => Err(InterpreterError::new(
                "MIR payload enum evaluation produced another value type",
            )),
            None => Err(InterpreterError::new(
                "MIR payload enum evaluation produced no value",
            )),
        }
    }

    fn pop_nullable_payload_enum(
        &mut self,
    ) -> Result<(mir::PayloadEnumType, Option<PayloadEnumValue>), InterpreterError> {
        match self.current_frame_mut()?.values.pop() {
            Some(EvaluationValue::NullablePayloadEnum { ty, value }) => Ok((ty, value)),
            Some(_) => Err(InterpreterError::new(
                "MIR nullable payload enum evaluation produced another value type",
            )),
            None => Err(InterpreterError::new(
                "MIR nullable payload enum evaluation produced no value",
            )),
        }
    }

    fn push_local_value(&mut self, value: LocalValue) -> Result<(), InterpreterError> {
        let value = match value {
            LocalValue::ByteRegion(value) => EvaluationValue::ByteRegion(value),
            LocalValue::Scalar(value) => EvaluationValue::Scalar(value),
            LocalValue::String(value) => EvaluationValue::String(value),
            LocalValue::Mixed(value) => EvaluationValue::Mixed(value),
            LocalValue::NullableScalar { ty, value } => {
                EvaluationValue::NullableScalar { ty, value }
            }
            LocalValue::NullableString(value) => EvaluationValue::NullableString(value),
            LocalValue::NullableMixed(value) => EvaluationValue::NullableMixed(value),
            LocalValue::Error(value) => EvaluationValue::Error(value),
            LocalValue::NullableError { interface, value } => {
                EvaluationValue::NullableError { interface, value }
            }
            LocalValue::Class { object, class } => EvaluationValue::Class { object, class },
            LocalValue::NullableClass { object, class } => {
                EvaluationValue::NullableClass { object, class }
            }
            LocalValue::SharedReference { control, class } => {
                EvaluationValue::SharedReference { control, class }
            }
            LocalValue::WeakReference { control, class } => {
                EvaluationValue::WeakReference { control, class }
            }
            LocalValue::NullableSharedReference { control, class } => {
                EvaluationValue::NullableSharedReference { control, class }
            }
            LocalValue::NullableWeakReference { control, class } => {
                EvaluationValue::NullableWeakReference { control, class }
            }
            LocalValue::WritableSharedReference { control, payload } => {
                EvaluationValue::WritableSharedReference { control, payload }
            }
            LocalValue::WritableWeakReference { control, payload } => {
                EvaluationValue::WritableWeakReference { control, payload }
            }
            LocalValue::NullableWritableSharedReference { control, payload } => {
                EvaluationValue::NullableWritableSharedReference { control, payload }
            }
            LocalValue::NullableWritableWeakReference { control, payload } => {
                EvaluationValue::NullableWritableWeakReference { control, payload }
            }
            LocalValue::SharedReferenceAccess {
                control,
                payload,
                writable,
            } => EvaluationValue::SharedReferenceAccess {
                control,
                payload,
                writable,
            },
            LocalValue::NullableSharedReferenceAccess {
                control,
                payload,
                writable,
            } => EvaluationValue::NullableSharedReferenceAccess {
                control,
                payload,
                writable,
            },
            LocalValue::Collection(value) => EvaluationValue::Collection(value),
            LocalValue::PayloadEnum(value) => EvaluationValue::PayloadEnum(value),
            LocalValue::NullablePayloadEnum { ty, value } => {
                EvaluationValue::NullablePayloadEnum { ty, value }
            }
            LocalValue::ForeignAggregate(value) => EvaluationValue::ForeignAggregate(value),
            LocalValue::NullableForeignAggregate { ty, value } => {
                EvaluationValue::NullableForeignAggregate { ty, value }
            }
            LocalValue::Function(value) => EvaluationValue::Function(value),
            LocalValue::NullableFunction {
                function_type,
                value,
            } => EvaluationValue::NullableFunction {
                function_type,
                value,
            },
            LocalValue::ClosureEnvironment(value) => EvaluationValue::ClosureEnvironment(value),
        };
        self.current_frame_mut()?.values.push(value);
        Ok(())
    }

    fn queue_collection_scalar_operand(
        &mut self,
        operand: &mir::Operand,
    ) -> Result<bool, InterpreterError> {
        match operand {
            mir::Operand::RegionLength(local) => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::Length(
                        *local,
                    )));
                Ok(true)
            }
            mir::Operand::RegionIndex {
                region,
                index,
                index_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::ByteRegion(byte_region::Task::Index {
                        region: *region,
                        span: *index_span,
                    }));
                frame.tasks.push(EvaluationTask::Rvalue((**index).clone()));
                Ok(true)
            }
            mir::Operand::CollectionLength(collection) => {
                self.current_frame_mut()?
                    .tasks
                    .push(EvaluationTask::CollectionLength(*collection));
                Ok(true)
            }
            mir::Operand::CollectionIndex {
                index_span,
                positional,
                collection,
                index,
                remove,
            } => {
                let frame = self.current_frame_mut()?;
                if *remove {
                    frame.tasks.push(EvaluationTask::LoadCollectionValue {
                        positional: *positional,
                        collection: *collection,
                        index_span: *index_span,
                        transfer: true,
                    });
                } else {
                    frame.tasks.push(EvaluationTask::CollectionIndexScalar(
                        *collection,
                        *positional,
                    ));
                }
                frame.tasks.push(EvaluationTask::SetPanicSite(*index_span));
                frame.tasks.push(EvaluationTask::Rvalue((**index).clone()));
                Ok(true)
            }
            mir::Operand::CollectionKeyAt {
                collection,
                offset,
                index_span,
            } => {
                let frame = self.current_frame_mut()?;
                frame
                    .tasks
                    .push(EvaluationTask::CollectionKeyScalar(*collection));
                frame.tasks.push(EvaluationTask::SetPanicSite(*index_span));
                frame.tasks.push(EvaluationTask::Rvalue((**offset).clone()));
                Ok(true)
            }
            mir::Operand::StringIntrinsic(call) => {
                self.queue_string_intrinsic((**call).clone())?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn queue_string_intrinsic(
        &mut self,
        mut call: mir::StringIntrinsicCall,
    ) -> Result<(), InterpreterError> {
        let arguments = std::mem::take(&mut call.args);
        let frame = self.current_frame_mut()?;
        frame.tasks.push(EvaluationTask::StringIntrinsic {
            kind: call.kind,
            result: call.result,
            argument_count: arguments.len(),
            span: call.span,
            argument_spans: call.argument_spans,
        });
        for argument in arguments.into_iter().rev() {
            frame.tasks.push(EvaluationTask::Rvalue(argument));
        }
        Ok(())
    }

    fn execute_string_intrinsic(
        &mut self,
        kind: mir::StringIntrinsicKind,
        result: mir::Type,
        arguments: Vec<LocalValue>,
        span: Span,
        argument_spans: &[Span],
    ) -> Result<Option<RuntimePanicEvent>, InterpreterError> {
        use mir::StringIntrinsicKind as Kind;

        let panic = |error: StringError| {
            let facts = match error {
                StringError::SliceLengthNegative => vec![RuntimeFact {
                    name: doria_diagnostic_catalogue::STRING_SLICE_LENGTH_FACT.to_string(),
                    value: RuntimeFactValue::Signed(
                        local_nullable_int(&arguments, 2)?.ok_or_else(|| {
                            InterpreterError::new(
                                "negative string slice length is unexpectedly absent",
                            )
                        })?,
                    ),
                }],
                StringError::PaddingLengthNegative => vec![RuntimeFact {
                    name: doria_diagnostic_catalogue::STRING_PADDING_REQUESTED_LENGTH_FACT
                        .to_string(),
                    value: RuntimeFactValue::Signed(local_int(&arguments, 1)?),
                }],
                StringError::RepetitionCountNegative => vec![RuntimeFact {
                    name: doria_diagnostic_catalogue::STRING_REPETITION_COUNT_FACT.to_string(),
                    value: RuntimeFactValue::Signed(local_int(&arguments, 1)?),
                }],
                StringError::PaddingTextEmpty => {
                    return Err(InterpreterError::new(
                        "empty string padding must use the operation-aware panic path",
                    ));
                }
                StringError::ResultTooLarge => Vec::new(),
            };
            Ok(Some(string_panic_event(
                error,
                kind,
                span,
                argument_spans,
                facts,
                None,
            )))
        };
        match kind {
            Kind::Hash => {
                let hash = local_string(&arguments, 0)?
                    .as_bytes()
                    .iter()
                    .fold(0xcbf29ce484222325u64, |hash, byte| {
                        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                    });
                self.push_scalar(mir::ScalarValue::Integer(
                    IntegerValue::from_i128(IntegerType::UInt64, i128::from(hash)).unwrap(),
                ))?;
            }
            Kind::GraphemeLength | Kind::DisplayWidth | Kind::ByteLength => {
                let text = local_string(&arguments, 0)?;
                let length = match kind {
                    Kind::GraphemeLength => doria_unicode::grapheme_count(text),
                    Kind::DisplayWidth => doria_unicode::display_width(text),
                    _ => doria_unicode::byte_length(text),
                };
                let Some(value) = i64::try_from(length).ok().and_then(|value| {
                    IntegerValue::from_i128(IntegerType::Int64, i128::from(value))
                }) else {
                    return panic(StringError::ResultTooLarge);
                };
                self.push_scalar(mir::ScalarValue::Integer(value))?;
            }
            Kind::IsEmpty => {
                self.push_scalar(mir::ScalarValue::Bool(doria_unicode::is_empty(
                    local_string(&arguments, 0)?,
                )))?;
            }
            Kind::ToBytes => {
                let collection = collection_result_id(result)?;
                self.push_byte_collection(collection, local_string(&arguments, 0)?.as_bytes())?;
            }
            Kind::AssertionQuote => {
                self.push_string(crate::assertions::quote_string(local_string(
                    &arguments, 0,
                )?))?;
            }
            Kind::AssertionDifference => {
                let actual = local_string(&arguments, 0)?;
                let expected = local_string(&arguments, 1)?;
                let mode = u8::try_from(local_int(&arguments, 2)?).map_err(|_| {
                    InterpreterError::new("assertion difference mode is outside u8 range")
                })?;
                self.push_string(crate::assertions::string_difference(actual, expected, mode))?;
            }
            Kind::AssertionBytesDifference => {
                let actual = collection_bytes(local_collection(&arguments, 0)?)?;
                let expected = collection_bytes(local_collection(&arguments, 1)?)?;
                self.push_string(crate::assertions::bytes_difference(&actual, &expected))?;
            }
            Kind::AssertionCountDifference => {
                self.push_string(crate::assertions::count_difference(
                    local_int(&arguments, 0)?,
                    local_int(&arguments, 1)?,
                ))?;
            }
            Kind::AssertionErrorPresentation => {
                self.push_string(crate::assertions::error_presentation(
                    local_string(&arguments, 0)?,
                    local_string(&arguments, 1)?,
                ))?;
            }
            Kind::AssertionCollectionPresentation => {
                let presentation = assertion_collection_presentation(
                    self.program,
                    local_collection(&arguments, 0)?,
                    local_string(&arguments, 1)?,
                )?;
                self.push_string(presentation)?;
            }
            Kind::Trim | Kind::TrimStart | Kind::TrimEnd => {
                let text = local_string(&arguments, 0)?;
                let mode = match kind {
                    Kind::Trim => TrimMode::Both,
                    Kind::TrimStart => TrimMode::Start,
                    Kind::TrimEnd => TrimMode::End,
                    _ => unreachable!(),
                };
                self.push_string(text[doria_unicode::trim_range(text, mode)].to_string())?;
            }
            Kind::Lower | Kind::Upper | Kind::LowerFirst | Kind::UpperFirst => {
                let text = local_string(&arguments, 0)?;
                let mapping = match kind {
                    Kind::Lower | Kind::LowerFirst => CaseMapping::Lower,
                    Kind::Upper | Kind::UpperFirst => CaseMapping::Upper,
                    _ => unreachable!(),
                };
                let first_only = matches!(kind, Kind::LowerFirst | Kind::UpperFirst);
                let length = match if first_only {
                    doria_unicode::first_case_output_length(text, mapping)
                } else {
                    doria_unicode::case_output_length(text, mapping)
                } {
                    Ok(length) => length,
                    Err(error) => return panic(error),
                };
                let mut output = vec![0; length];
                let written = if first_only {
                    doria_unicode::write_first_case(text, mapping, &mut output)
                } else {
                    doria_unicode::write_case(text, mapping, &mut output)
                };
                if let Err(error) = written {
                    return panic(error);
                }
                self.push_string(unsafe { String::from_utf8_unchecked(output) })?;
            }
            Kind::Contains | Kind::StartsWith | Kind::EndsWith => {
                let text = local_string(&arguments, 0)?;
                let needle = local_string(&arguments, 1)?;
                let value = match kind {
                    Kind::Contains => doria_unicode::contains(text, needle),
                    Kind::StartsWith => doria_unicode::starts_with(text, needle),
                    Kind::EndsWith => doria_unicode::ends_with(text, needle),
                    _ => unreachable!(),
                };
                self.push_scalar(mir::ScalarValue::Bool(value))?;
            }
            Kind::ContainsIgnoreCase | Kind::StartsWithIgnoreCase | Kind::EndsWithIgnoreCase => {
                let text = local_string(&arguments, 0)?;
                let needle = local_string(&arguments, 1)?;
                let value = match kind {
                    Kind::ContainsIgnoreCase => doria_unicode::contains_ignore_case(text, needle),
                    Kind::StartsWithIgnoreCase => {
                        doria_unicode::starts_with_ignore_case(text, needle)
                    }
                    Kind::EndsWithIgnoreCase => doria_unicode::ends_with_ignore_case(text, needle),
                    _ => unreachable!(),
                };
                match value {
                    Ok(value) => self.push_scalar(mir::ScalarValue::Bool(value))?,
                    Err(error) => return panic(error),
                }
            }
            Kind::EqualsIgnoreCase => {
                let left = local_string(&arguments, 0)?;
                let right = local_string(&arguments, 1)?;
                let length = match doria_unicode::case_output_length(left, CaseMapping::Fold) {
                    Ok(length) => length,
                    Err(error) => return panic(error),
                };
                let mut scratch = vec![0; length];
                let value = match doria_unicode::equals_ignore_case(left, right, &mut scratch) {
                    Ok(value) => value,
                    Err(error) => return panic(error),
                };
                self.push_scalar(mir::ScalarValue::Bool(value))?;
            }
            Kind::IndexOf
            | Kind::LastIndexOf
            | Kind::IndexOfIgnoreCase
            | Kind::LastIndexOfIgnoreCase => {
                let text = local_string(&arguments, 0)?;
                let needle = local_string(&arguments, 1)?;
                let index = match kind {
                    Kind::IndexOf => Ok(doria_unicode::first_index_of(text, needle)),
                    Kind::LastIndexOf => Ok(doria_unicode::last_index_of(text, needle)),
                    Kind::IndexOfIgnoreCase => {
                        doria_unicode::first_index_of_ignore_case(text, needle)
                    }
                    Kind::LastIndexOfIgnoreCase => {
                        doria_unicode::last_index_of_ignore_case(text, needle)
                    }
                    _ => unreachable!(),
                };
                let index = match index {
                    Ok(index) => index,
                    Err(error) => return panic(error),
                };
                let value = match index {
                    Some(index) => {
                        let Ok(index) = i64::try_from(index) else {
                            return panic(StringError::ResultTooLarge);
                        };
                        Some(
                            IntegerValue::from_i128(IntegerType::Int64, i128::from(index))
                                .expect("i64 fits Doria int"),
                        )
                    }
                    None => None,
                };
                self.push_nullable_scalar(
                    mir::ScalarType::Integer(IntegerType::Int64),
                    value.map(mir::ScalarValue::Integer),
                )?;
            }
            Kind::CountOccurrences => {
                let count = match doria_unicode::count_occurrences(
                    local_string(&arguments, 0)?,
                    local_string(&arguments, 1)?,
                ) {
                    Ok(count) => count,
                    Err(error) => return panic(error),
                };
                let Ok(count) = i64::try_from(count) else {
                    return panic(StringError::ResultTooLarge);
                };
                self.push_scalar(mir::ScalarValue::Integer(
                    IntegerValue::from_i128(IntegerType::Int64, i128::from(count))
                        .expect("i64 fits Doria int"),
                ))?;
            }
            Kind::Replace => {
                let text = local_string(&arguments, 0)?;
                let search = local_string(&arguments, 1)?;
                let replacement = local_string(&arguments, 2)?;
                let length =
                    match doria_unicode::replacement_output_length(text, search, replacement) {
                        Ok(length) => length,
                        Err(error) => return panic(error),
                    };
                let mut output = vec![0; length];
                if let Err(error) =
                    doria_unicode::write_replacement(text, search, replacement, &mut output)
                {
                    return panic(error);
                }
                self.push_string(unsafe { String::from_utf8_unchecked(output) })?;
            }
            Kind::Split => {
                let text = local_string(&arguments, 0)?;
                let separator = local_string(&arguments, 1)?;
                if let Err(error) = doria_unicode::split_field_count(text, separator) {
                    return panic(error);
                }
                let mut entries = Vec::new();
                doria_unicode::split_fields(text, separator, |field| {
                    entries.push((None, LocalValue::String(SharedString::from(field))));
                });
                self.current_frame_mut()?
                    .values
                    .push(EvaluationValue::Collection(CollectionValue::new(
                        collection_result_id(result)?,
                        entries,
                    )));
            }
            Kind::Join => {
                let separator = local_string(&arguments, 0)?;
                let values = local_collection(&arguments, 1)?;
                let entries = values.entries();
                let mut length = 0usize;
                for (index, (_, value)) in entries.iter().enumerate() {
                    let LocalValue::String(value) = value else {
                        return Err(InterpreterError::new(
                            "String join observed a non-string list element",
                        ));
                    };
                    length = match doria_unicode::checked_add(length, value.len()) {
                        Ok(length) => length,
                        Err(error) => return panic(error),
                    };
                    if index != 0 {
                        length = match doria_unicode::checked_add(length, separator.len()) {
                            Ok(length) => length,
                            Err(error) => return panic(error),
                        };
                    }
                }
                let mut output = String::with_capacity(length);
                for (index, (_, value)) in entries.iter().enumerate() {
                    if index != 0 {
                        output.push_str(separator);
                    }
                    let LocalValue::String(value) = value else {
                        unreachable!("validated List<string>");
                    };
                    output.push_str(value);
                }
                drop(entries);
                self.push_string(output)?;
            }
            Kind::Slice => {
                let text = local_string(&arguments, 0)?;
                let start = local_int(&arguments, 1)?;
                let length = local_nullable_int(&arguments, 2)?;
                let range = match doria_unicode::slice_range(text, start, length) {
                    Ok(range) => range,
                    Err(error) => return panic(error),
                };
                self.push_string(text[range].to_string())?;
            }
            Kind::GraphemeBoundaryAfter => {
                let text = local_string(&arguments, 0)?;
                let offset = usize::try_from(local_int(&arguments, 1)?).unwrap_or(text.len());
                let end = doria_unicode::grapheme_boundary_after(text, offset);
                let Some(value) = i64::try_from(end).ok().and_then(|value| {
                    IntegerValue::from_i128(IntegerType::Int64, i128::from(value))
                }) else {
                    return panic(StringError::ResultTooLarge);
                };
                self.push_scalar(mir::ScalarValue::Integer(value))?;
            }
            Kind::TextBetween => {
                let text = local_string(&arguments, 0)?;
                let part = match (
                    usize::try_from(local_int(&arguments, 1)?),
                    usize::try_from(local_int(&arguments, 2)?),
                ) {
                    (Ok(start), Ok(end)) => doria_unicode::text_between(text, start, end),
                    _ => "",
                };
                self.push_string(part.to_string())?;
            }
            Kind::Repeat => {
                let text = local_string(&arguments, 0)?;
                let count = local_int(&arguments, 1)?;
                let length = match doria_unicode::repetition_output_length(text, count) {
                    Ok(length) => length,
                    Err(error) => return panic(error),
                };
                let mut output = vec![0; length];
                if let Err(error) = doria_unicode::write_repetition(text, count, &mut output) {
                    return panic(error);
                }
                self.push_string(unsafe { String::from_utf8_unchecked(output) })?;
            }
            Kind::PadStart | Kind::PadEnd => {
                let text = local_string(&arguments, 0)?;
                let length = local_int(&arguments, 1)?;
                let padding = local_string(&arguments, 2)?;
                let output_length = match doria_unicode::padding_output_length(
                    text, length, padding,
                ) {
                    Ok(length) => length,
                    Err(StringError::PaddingTextEmpty) => {
                        let current = doria_unicode::grapheme_count(text) as u64;
                        let padding_length = doria_unicode::grapheme_count(padding) as u64;
                        let operation = if kind == Kind::PadStart {
                            "padStart"
                        } else {
                            "padEnd"
                        };
                        let facts = vec![
                            RuntimeFact {
                                name: doria_diagnostic_catalogue::STRING_PADDING_OPERATION_FACT
                                    .to_string(),
                                value: RuntimeFactValue::StaticString(operation.to_string()),
                            },
                            RuntimeFact {
                                name: doria_diagnostic_catalogue::STRING_PADDING_VALUE_FACT
                                    .to_string(),
                                value: RuntimeFactValue::StaticString(text.to_string()),
                            },
                            RuntimeFact {
                                name:
                                    doria_diagnostic_catalogue::STRING_PADDING_CURRENT_LENGTH_FACT
                                        .to_string(),
                                value: RuntimeFactValue::Unsigned(current),
                            },
                            RuntimeFact {
                                name: doria_diagnostic_catalogue::STRING_PADDING_REQUESTED_GRAPHEME_LENGTH_FACT
                                    .to_string(),
                                value: RuntimeFactValue::Signed(length),
                            },
                            RuntimeFact {
                                name: doria_diagnostic_catalogue::STRING_PADDING_PADDING_LENGTH_FACT
                                    .to_string(),
                                value: RuntimeFactValue::Unsigned(padding_length),
                            },
                        ];
                        return Ok(Some(string_panic_event(
                            StringError::PaddingTextEmpty,
                            kind,
                            span,
                            argument_spans,
                            facts,
                            Some(format!(
                                "`{operation}` was asked to extend `\"{text}\"` from {current} to {length} graphemes,\nbut an empty padding string cannot add any graphemes."
                            )),
                        )));
                    }
                    Err(error) => return panic(error),
                };
                let mut output = vec![0; output_length];
                let side = if kind == Kind::PadStart {
                    PadSide::Start
                } else {
                    PadSide::End
                };
                if let Err(error) =
                    doria_unicode::write_padding(text, length, padding, side, &mut output)
                {
                    return panic(error);
                }
                self.push_string(unsafe { String::from_utf8_unchecked(output) })?;
            }
            Kind::FromBytes => {
                let bytes = collection_bytes(local_collection(&arguments, 0)?)?;
                match String::from_utf8(bytes) {
                    Ok(value) => self.push_nullable_string(Some(value.into()))?,
                    Err(_) => self.push_nullable_string(None)?,
                }
            }
        }
        Ok(None)
    }

    fn pop_integer(&mut self) -> Result<IntegerValue, InterpreterError> {
        match self.pop_scalar()? {
            mir::ScalarValue::Integer(value) => Ok(value),
            _ => Err(InterpreterError::new(
                "MIR integer evaluation produced another scalar type",
            )),
        }
    }

    fn pop_float(&mut self) -> Result<FloatValue, InterpreterError> {
        match self.pop_scalar()? {
            mir::ScalarValue::Float(value) => Ok(value),
            _ => Err(InterpreterError::new(
                "MIR float evaluation produced another scalar type",
            )),
        }
    }

    fn pop_bool(&mut self) -> Result<bool, InterpreterError> {
        match self.pop_scalar()? {
            mir::ScalarValue::Bool(value) => Ok(value),
            _ => Err(InterpreterError::new(
                "MIR bool evaluation produced another scalar type",
            )),
        }
    }

    fn eval_operand(&self, operand: &mir::Operand) -> Result<mir::ScalarValue, InterpreterError> {
        match operand {
            mir::Operand::CollectionIteratorPosition { receiver, .. } => {
                let carrier = self.error_local(*receiver)?;
                let (_, position) =
                    self.collection_iterators
                        .get(&carrier.object)
                        .ok_or_else(|| {
                            InterpreterError::new("cursor position was used after destruction")
                        })?;
                Ok(mir::ScalarValue::Integer(
                    IntegerValue::from_i128(IntegerType::Int64, *position as i128)
                        .ok_or_else(|| InterpreterError::new("cursor position overflow"))?,
                ))
            }
            mir::Operand::Scalar(value) | mir::Operand::Constant { value, .. } => Ok(*value),
            mir::Operand::Local(id) => match read_local(&self.current_frame()?.locals, *id)? {
                LocalValue::Scalar(value) => Ok(*value),
                LocalValue::String(_) => Err(InterpreterError::new(format!(
                    "MIR string local local{} was used as a scalar value",
                    id.0
                ))),
                LocalValue::Mixed(_) | LocalValue::NullableMixed(_) => Err(InterpreterError::new(
                    format!("MIR mixed local local{} was used as a scalar value", id.0),
                )),
                LocalValue::Error(_) | LocalValue::NullableError { .. } => {
                    Err(InterpreterError::new(format!(
                        "MIR Error local local{} was used as a scalar value",
                        id.0
                    )))
                }
                LocalValue::NullableString(_) => Err(InterpreterError::new(format!(
                    "MIR nullable-string local local{} was used as a scalar value",
                    id.0
                ))),
                LocalValue::NullableScalar { .. } | LocalValue::NullableClass { .. } => {
                    Err(InterpreterError::new(format!(
                        "MIR nullable local local{} was used as a scalar value",
                        id.0
                    )))
                }
                LocalValue::Class { .. } => Err(InterpreterError::new(format!(
                    "MIR class local local{} was used as a scalar value",
                    id.0
                ))),
                LocalValue::SharedReference { .. }
                | LocalValue::WeakReference { .. }
                | LocalValue::NullableSharedReference { .. }
                | LocalValue::NullableWeakReference { .. }
                | LocalValue::WritableSharedReference { .. }
                | LocalValue::WritableWeakReference { .. }
                | LocalValue::NullableWritableSharedReference { .. }
                | LocalValue::NullableWritableWeakReference { .. }
                | LocalValue::SharedReferenceAccess { .. }
                | LocalValue::NullableSharedReferenceAccess { .. } => {
                    Err(InterpreterError::new(format!(
                        "MIR shared handle local local{} was used as a scalar value",
                        id.0
                    )))
                }
                LocalValue::Collection(_) => Err(InterpreterError::new(format!(
                    "MIR collection local local{} was used as a scalar value",
                    id.0
                ))),
                LocalValue::ByteRegion(_) => Err(InterpreterError::new(
                    "MIR byte region was used as a scalar",
                )),
                LocalValue::ForeignAggregate(_) | LocalValue::NullableForeignAggregate { .. } => {
                    Err(InterpreterError::new(
                        "MIR foreign aggregate local was used as another value type",
                    ))
                }
                LocalValue::PayloadEnum(_) | LocalValue::NullablePayloadEnum { .. } => {
                    Err(InterpreterError::new(format!(
                        "MIR payload enum local local{} was used as a scalar value",
                        id.0
                    )))
                }
                LocalValue::Function(_) | LocalValue::NullableFunction { .. } => {
                    Err(InterpreterError::new(format!(
                        "MIR function local local{} was used as a scalar value",
                        id.0
                    )))
                }
                LocalValue::ClosureEnvironment(_) => Err(InterpreterError::new(format!(
                    "MIR closure environment local local{} was used as a scalar value",
                    id.0
                ))),
            },
            mir::Operand::NullablePayload(id) => {
                match read_local(&self.current_frame()?.locals, *id)? {
                    LocalValue::NullableScalar {
                        value: Some(value), ..
                    } => Ok(*value),
                    LocalValue::NullableScalar { value: None, .. } => Err(InterpreterError::new(
                        "MIR nullable payload was read while null",
                    )),
                    _ => Err(InterpreterError::new(
                        "MIR nullable payload has another type",
                    )),
                }
            }
            mir::Operand::Static(id) => match self.statics.get(id.0) {
                Some(LocalValue::Scalar(value)) => Ok(*value),
                _ => Err(InterpreterError::new(format!(
                    "MIR static{} was used as scalar",
                    id.0
                ))),
            },
            mir::Operand::Property { object, property } => {
                match self.read_property(*object, *property)? {
                    LocalValue::Scalar(value) => Ok(value),
                    _ => Err(InterpreterError::new(format!(
                        "MIR property{} was used as a scalar value",
                        property.index
                    ))),
                }
            }
            mir::Operand::CollectionLength(_)
            | mir::Operand::RegionLength(_)
            | mir::Operand::RegionIndex { .. }
            | mir::Operand::CollectionIndex { .. }
            | mir::Operand::CollectionKeyAt { .. } => Err(InterpreterError::new(
                "MIR collection operand requires queued evaluation",
            )),
            mir::Operand::StringIntrinsic(_) => Err(InterpreterError::new(
                "String intrinsic scalar operand was not queued",
            )),
            mir::Operand::MixedPayload { mixed, tag } => {
                let value =
                    mixed_value_from_local(read_local(&self.current_frame()?.locals, *mixed)?)
                        .ok_or_else(|| {
                            InterpreterError::new(
                                "MIR mixed scalar payload references another local type",
                            )
                        })?;
                if value.tag() != Some(*tag) {
                    return Err(InterpreterError::new(
                        "MIR mixed scalar payload observed another tag",
                    ));
                }
                let MixedValue::Scalar { value, .. } = value else {
                    return Err(InterpreterError::new(
                        "MIR mixed scalar payload observed non-scalar payload",
                    ));
                };
                Ok(*value)
            }
        }
    }

    fn read_property(
        &self,
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
    ) -> Result<LocalValue, InterpreterError> {
        let object_id = match self.read_local_value(object)? {
            LocalValue::Class { object, .. } => object,
            LocalValue::NullableClass {
                object: Some(object),
                ..
            } => object,
            _ => {
                return Err(InterpreterError::new(format!(
                    "MIR property access uses non-class local local{}",
                    object.0
                )));
            }
        };
        self.read_object_property(object_id, property)
    }

    fn read_object_property(
        &self,
        object_id: usize,
        property: crate::class_layout::PropertyId,
    ) -> Result<LocalValue, InterpreterError> {
        let object_value = self.heap.get(&object_id).ok_or_else(|| {
            InterpreterError::new(format!("MIR object {object_id} is not allocated"))
        })?;
        if !class_is_subtype(self.program, object_value.class, property.class) {
            return Err(InterpreterError::new(format!(
                "MIR property access expected class#{} but object has class#{}",
                property.class.0, object_value.class.0
            )));
        }
        if let Some(place) = object_value.retained_places.get(&property.index) {
            return self.read_place(*place);
        }
        object_value
            .properties
            .get(property.index)
            .and_then(|value| value.clone())
            .ok_or_else(|| {
                InterpreterError::new(format!(
                    "MIR property{} was read before assignment",
                    property.index
                ))
            })
    }

    fn bind_retained_property(
        &mut self,
        receiver: mir::LocalId,
        property: crate::class_layout::PropertyId,
        value: &mir::Rvalue,
    ) -> Result<(), InterpreterError> {
        let source = value.direct_place_local().ok_or_else(|| {
            InterpreterError::new("retained field initializer has no constructor source")
        })?;
        let place = self.current_frame()?.local_origins[source.0].ok_or_else(|| {
            InterpreterError::new("retained field initializer has no caller place")
        })?;
        let LocalValue::Class { object, .. } = self.read_local_value(receiver)? else {
            return Err(InterpreterError::new(
                "retained field receiver is not a class",
            ));
        };
        let object = self
            .heap
            .get_mut(&object)
            .ok_or_else(|| InterpreterError::new("retained field receiver is unavailable"))?;
        match object.retained_places.entry(property.index) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(place);
                Ok(())
            }
            std::collections::btree_map::Entry::Occupied(_) => Err(InterpreterError::new(
                "retained field was already initialized",
            )),
        }
    }

    fn assign_property(
        &mut self,
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
        value: LocalValue,
        kind: mir::PropertyWriteKind,
    ) -> Result<Option<LocalValue>, InterpreterError> {
        let object_id = match read_local(&self.current_frame()?.locals, object)? {
            LocalValue::Class { object, .. } => *object,
            LocalValue::NullableClass {
                object: Some(object),
                ..
            } => *object,
            _ => {
                return Err(InterpreterError::new(format!(
                    "MIR property assignment uses non-class local local{}",
                    object.0
                )));
            }
        };
        let object_value = self.heap.get_mut(&object_id).ok_or_else(|| {
            InterpreterError::new(format!("MIR object {object_id} is not allocated"))
        })?;
        if !class_is_subtype(self.program, object_value.class, property.class) {
            return Err(InterpreterError::new(format!(
                "MIR property assignment expected class#{} but object has class#{}",
                property.class.0, object_value.class.0
            )));
        }
        let slot = object_value
            .properties
            .get_mut(property.index)
            .ok_or_else(|| {
                InterpreterError::new(format!("MIR property{} does not exist", property.index))
            })?;
        match (kind, slot.is_some()) {
            (mir::PropertyWriteKind::Initialize, true) => {
                return Err(InterpreterError::new(
                    "MIR property initialization targets initialized storage",
                ));
            }
            (
                mir::PropertyWriteKind::Replace | mir::PropertyWriteKind::InitializeOverride,
                false,
            ) => {
                return Err(InterpreterError::new(
                    "MIR property replacement targets uninitialized storage",
                ));
            }
            _ => {}
        }
        Ok(slot.replace(value))
    }

    fn take_property(
        &mut self,
        object: mir::LocalId,
        property: crate::class_layout::PropertyId,
    ) -> Result<LocalValue, InterpreterError> {
        let object_id = match read_local(&self.current_frame()?.locals, object)? {
            LocalValue::Class { object, .. }
            | LocalValue::NullableClass {
                object: Some(object),
                ..
            } => *object,
            _ => {
                return Err(InterpreterError::new(format!(
                    "MIR property transfer uses non-class local local{}",
                    object.0
                )));
            }
        };
        let object_value = self.heap.get_mut(&object_id).ok_or_else(|| {
            InterpreterError::new(format!("MIR object {object_id} is not allocated"))
        })?;
        if !class_is_subtype(self.program, object_value.class, property.class) {
            return Err(InterpreterError::new(
                "MIR property transfer uses another class layout",
            ));
        }
        object_value
            .properties
            .get_mut(property.index)
            .and_then(Option::take)
            .ok_or_else(|| {
                InterpreterError::new(format!(
                    "MIR property{} was moved before use",
                    property.index
                ))
            })
    }

    fn drop_class_local(&mut self, local: mir::LocalId) -> Result<(), InterpreterError> {
        let Some(value) = self
            .current_frame_mut()?
            .locals
            .get_mut(local.0)
            .ok_or_else(|| {
                InterpreterError::new(format!("MIR local local{} does not exist", local.0))
            })?
            .take()
        else {
            return Ok(());
        };
        match value {
            LocalValue::Class { object, class }
            | LocalValue::NullableClass {
                object: Some(object),
                class,
            } => self
                .current_frame_mut()?
                .tasks
                .push(EvaluationTask::DropObject { object, class }),
            LocalValue::NullableClass { object: None, .. } => {}
            _ => {
                return Err(InterpreterError::new(format!(
                    "MIR drop local{} did not contain a class value",
                    local.0
                )));
            }
        }
        Ok(())
    }

    fn read_or_take_local(
        &mut self,
        local: mir::LocalId,
        transfer: bool,
    ) -> Result<LocalValue, InterpreterError> {
        if transfer {
            return self
                .current_frame_mut()?
                .locals
                .get_mut(local.0)
                .ok_or_else(|| {
                    InterpreterError::new(format!("MIR local local{} does not exist", local.0))
                })?
                .take()
                .ok_or_else(|| {
                    InterpreterError::new(format!(
                        "MIR local local{} was moved before use",
                        local.0
                    ))
                });
        }
        self.read_local_value(local)
    }

    fn read_local_value(&self, local: mir::LocalId) -> Result<LocalValue, InterpreterError> {
        let frame = self.current_frame()?;
        let function = function_in(self.program, frame.function)?;
        let definition = local_in(function, local)?;
        if crate::native_closure_abi::local_reads_borrow_home(function, definition) {
            if let Some(origin) = frame.local_origins[local.0] {
                return self.read_place(InterpreterPlace {
                    ty: definition.ty,
                    ..origin
                });
            }
        }
        Ok(read_local(&frame.locals, local)?.clone())
    }

    fn drop_shared_local(
        &mut self,
        local: mir::LocalId,
        weak: bool,
    ) -> Result<(), InterpreterError> {
        let Some(value) = self
            .current_frame_mut()?
            .locals
            .get_mut(local.0)
            .ok_or_else(|| {
                InterpreterError::new(format!("MIR local local{} does not exist", local.0))
            })?
            .take()
        else {
            return Ok(());
        };
        let control = match (weak, value) {
            (false, LocalValue::SharedReference { control, .. })
            | (
                false,
                LocalValue::NullableSharedReference {
                    control: Some(control),
                    ..
                },
            ) => Some(control),
            (false, LocalValue::NullableSharedReference { control: None, .. }) => None,
            (true, LocalValue::WeakReference { control, .. }) => Some(control),
            (
                true,
                LocalValue::NullableWeakReference {
                    control: Some(control),
                    ..
                },
            ) => Some(control),
            (true, LocalValue::NullableWeakReference { control: None, .. }) => None,
            _ => {
                return Err(InterpreterError::new(format!(
                    "MIR shared drop local{} contained another value type",
                    local.0
                )));
            }
        };
        if let Some(control) = control {
            self.current_frame_mut()?.tasks.push(if weak {
                EvaluationTask::ReleaseWeak(control)
            } else {
                EvaluationTask::ReleaseShared(control)
            });
        }
        Ok(())
    }

    fn drop_writable_shared_local(
        &mut self,
        local: mir::LocalId,
        kind: WritableDropKind,
    ) -> Result<(), InterpreterError> {
        let Some(value) = self
            .current_frame_mut()?
            .locals
            .get_mut(local.0)
            .ok_or_else(|| {
                InterpreterError::new(format!("MIR local local{} does not exist", local.0))
            })?
            .take()
        else {
            return Ok(());
        };
        let task = match (kind, value) {
            (WritableDropKind::Strong, LocalValue::WritableSharedReference { control, .. })
            | (
                WritableDropKind::Strong,
                LocalValue::NullableWritableSharedReference {
                    control: Some(control),
                    ..
                },
            ) => Some(EvaluationTask::ReleaseWritableShared(control)),
            (
                WritableDropKind::Strong,
                LocalValue::NullableWritableSharedReference { control: None, .. },
            ) => None,
            (WritableDropKind::Weak, LocalValue::WritableWeakReference { control, .. })
            | (
                WritableDropKind::Weak,
                LocalValue::NullableWritableWeakReference {
                    control: Some(control),
                    ..
                },
            ) => Some(EvaluationTask::ReleaseWritableWeak(control)),
            (
                WritableDropKind::Weak,
                LocalValue::NullableWritableWeakReference { control: None, .. },
            ) => None,
            (
                WritableDropKind::Access,
                LocalValue::SharedReferenceAccess {
                    control, writable, ..
                },
            ) => Some(EvaluationTask::ReleaseSharedAccess { control, writable }),
            (
                WritableDropKind::Access,
                LocalValue::NullableSharedReferenceAccess {
                    control: Some(control),
                    writable,
                    ..
                },
            ) => Some(EvaluationTask::ReleaseSharedAccess { control, writable }),
            (
                WritableDropKind::Access,
                LocalValue::NullableSharedReferenceAccess { control: None, .. },
            ) => None,
            _ => {
                return Err(InterpreterError::new(format!(
                    "MIR writable shared drop local{} contained another value type",
                    local.0
                )));
            }
        };
        if let Some(task) = task {
            self.current_frame_mut()?.tasks.push(task);
        }
        Ok(())
    }

    fn queue_object_drop(
        &mut self,
        object: usize,
        static_class: crate::class_layout::ClassId,
    ) -> Result<(), InterpreterError> {
        if self.transfer_groups.contains_key(&object) {
            return self.drop_transfer_group(object);
        }
        let value = self.heap.get(&object).ok_or_else(|| {
            InterpreterError::new(format!("MIR object {object} is not allocated"))
        })?;
        let class = value.class;
        if !class_is_subtype(self.program, class, static_class) {
            return Err(InterpreterError::new(format!(
                "MIR drop expected class#{} but object has class#{}",
                static_class.0, class.0
            )));
        }
        let frame = self.current_frame_mut()?;
        frame
            .tasks
            .push(EvaluationTask::FreeObject { object, class });
        if let Some(set) = self.readiness_sets.remove(&object) {
            for (_, value) in set.members.into_values() {
                let value = value.ok_or_else(|| {
                    InterpreterError::new("registration source was transferred during set cleanup")
                })?;
                let mut drops = Vec::new();
                collect_owned_objects_from_value(value, &mut drops);
                for drop in drops {
                    self.push_owned_drop_task(drop)?;
                }
            }
        }
        self.transfer_plans.remove(&object);
        self.queue_object_phase(object, class)
    }

    fn queue_object_phase(
        &mut self,
        object: usize,
        class: crate::class_layout::ClassId,
    ) -> Result<(), InterpreterError> {
        let destructor = class_in(self.program, class)?.destructor;
        let frame = self.current_frame_mut()?;
        frame
            .tasks
            .push(EvaluationTask::DropObjectProperties { object, class });
        let call_site = frame.active_panic_site;
        if let Some(function) = destructor {
            self.push_frame(
                function,
                &[LocalValue::Class { object, class }],
                &[None],
                Some(ReturnExpectation::Void),
                Some(call_site),
            )?;
        }
        Ok(())
    }

    fn queue_object_property_drops(
        &mut self,
        object: usize,
        class: crate::class_layout::ClassId,
    ) -> Result<(), InterpreterError> {
        let class_definition = class_in(self.program, class)?;
        let parent = class_definition.parent;
        let first_property = parent
            .map(|parent| class_in(self.program, parent).map(|class| class.properties.len()))
            .transpose()?
            .unwrap_or(0);
        let property_count = class_definition.properties.len();
        let object_value = self.heap.get_mut(&object).ok_or_else(|| {
            InterpreterError::new(format!("MIR object {object} is not allocated"))
        })?;
        if !class_is_subtype(self.program, object_value.class, class) {
            return Err(InterpreterError::new(format!(
                "MIR property drop expected class#{} but object has class#{}",
                class.0, object_value.class.0
            )));
        }
        let mut drops = Vec::new();
        object_value
            .retained_places
            .retain(|index, _| !(first_property..property_count).contains(index));
        for (property, definition) in object_value.properties[first_property..property_count]
            .iter_mut()
            .zip(&class_definition.properties[first_property..property_count])
        {
            if let Some(value) = property.take() {
                if definition.borrowed_source.is_none() || !definition.ty.has_move_ownership() {
                    collect_owned_objects_from_value(value, &mut drops);
                }
            }
        }
        if let Some(parent) = parent {
            self.current_frame_mut()?
                .tasks
                .push(EvaluationTask::DropObjectPhase {
                    object,
                    class: parent,
                });
        }
        for drop in drops {
            self.push_owned_drop_task(drop)?;
        }
        Ok(())
    }

    fn free_object(
        &mut self,
        object: usize,
        class: crate::class_layout::ClassId,
    ) -> Result<(), InterpreterError> {
        let Some(value) = self.heap.remove(&object) else {
            return Ok(());
        };
        if value.class != class {
            return Err(InterpreterError::new(format!(
                "MIR free expected class#{} but object has class#{}",
                class.0, value.class.0
            )));
        }
        if class_in(self.program, class)?.runtime_payload
            == Some(mir::RuntimeClassPayload::CancellationSource)
        {
            inline_value::release_source_claim(&mut self.cancellation_states, object as u128)?;
        }
        self.release_file_owner(object);
        self.release_child_process(object)?;
        Ok(())
    }

    fn cleanup_current_frame(&mut self) -> Result<(), InterpreterError> {
        let function = function_in(self.program, self.current_frame()?.function)?;
        let owned_classes = function
            .locals
            .iter()
            .filter_map(|local| match (local.owned, local.ty) {
                (true, mir::Type::Class(_)) => Some(local.id),
                _ => None,
            })
            .collect::<Vec<_>>();
        let owned_collections = function
            .locals
            .iter()
            .filter_map(|local| match (local.owned, local.ty) {
                (true, mir::Type::Collection(_)) => Some(local.id),
                _ => None,
            })
            .collect::<Vec<_>>();
        let owned_mixed = function
            .locals
            .iter()
            .filter_map(|local| match (local.owned, local.ty) {
                (true, mir::Type::Mixed | mir::Type::NullableMixed) => Some(local.id),
                _ => None,
            })
            .collect::<Vec<_>>();
        for local in owned_mixed {
            self.drop_mixed_local(local)?;
        }
        for local in owned_classes {
            self.drop_class_local(local)?;
        }
        for local in owned_collections {
            self.drop_collection_local(local)?;
        }
        Ok(())
    }

    fn current_frame(&self) -> Result<&CallFrame, InterpreterError> {
        self.frames
            .last()
            .ok_or_else(|| InterpreterError::new("MIR interpreter has no active call frame"))
    }

    fn integer_panic_event(panic: IntegerPanic, span: Span) -> RuntimePanicEvent {
        RuntimePanicEvent {
            code: panic.code(),
            operation_span: span,
            primary_span: span,
            facts: Vec::new(),
            explanation: None,
        }
    }

    fn current_frame_mut(&mut self) -> Result<&mut CallFrame, InterpreterError> {
        self.frames
            .last_mut()
            .ok_or_else(|| InterpreterError::new("MIR interpreter has no active call frame"))
    }

    fn set_active_panic_site(&mut self, span: Span) -> Result<(), InterpreterError> {
        if !function_in(self.program, self.current_frame()?.function)?.owns_diagnostic_frame() {
            return Ok(());
        }
        self.current_frame_mut()?.active_panic_site = span;
        Ok(())
    }

    fn collection_local(&self, local: mir::LocalId) -> Result<CollectionValue, InterpreterError> {
        match self.read_local_value(local)? {
            LocalValue::Collection(value) => Ok(value),
            _ => Err(InterpreterError::new(format!(
                "MIR local local{} is not a collection",
                local.0
            ))),
        }
    }

    fn core_collection_operation(
        &mut self,
        local: mir::LocalId,
        operation: mir::CoreCollectionOperation,
    ) -> Result<Option<&'static str>, InterpreterError> {
        use mir::CoreCollectionOperation as Op;
        let collection = self.collection_local(local)?.clone();
        let integer = |local| match read_local(&self.current_frame()?.locals, local)? {
            LocalValue::Scalar(mir::ScalarValue::Integer(value)) => Ok(value.bits),
            _ => Err(InterpreterError::new(
                "core collection index/hash is not an integer",
            )),
        };
        let int_value = |value| {
            LocalValue::Scalar(mir::ScalarValue::Integer(IntegerValue::from_bits(
                IntegerType::Int64,
                value,
            )))
        };
        let mut outputs = Vec::new();
        match operation {
            Op::RequireKey { position } => {
                if (integer(position)? as i64) < 0 {
                    return Ok(Some("P1312"));
                }
            }
            Op::Insert {
                position,
                key,
                value,
                hash,
                ..
            } => {
                let position = integer(position)? as usize;
                let hash = hash.map(integer).transpose()?;
                if position > collection.entries.borrow().len() {
                    return Err(InterpreterError::new(
                        "core collection insertion is out of bounds",
                    ));
                }
                let mut take = |local: mir::LocalId| {
                    self.current_frame_mut()?.locals[local.0]
                        .take()
                        .ok_or_else(|| {
                            InterpreterError::new("core collection transfers an ended local")
                        })
                };
                let key = key.map(&mut take).transpose()?;
                let value = take(value)?;
                collection
                    .entries
                    .borrow_mut()
                    .insert(position, (key, value));
                if let Some(hash) = hash {
                    collection.core_hashes.borrow_mut().insert(position, hash);
                }
            }
            Op::Remove {
                position,
                key,
                value,
            } => {
                let position = integer(position)? as usize;
                if position >= collection.entries.borrow().len() {
                    return Err(InterpreterError::new(
                        "core collection removal is out of bounds",
                    ));
                }
                let (removed_key, removed_value) = collection.entries.borrow_mut().remove(position);
                if !collection.core_hashes.borrow().is_empty() {
                    collection.core_hashes.borrow_mut().remove(position);
                }
                if let Some(key) = key {
                    outputs.push((
                        key,
                        removed_key.ok_or_else(|| {
                            InterpreterError::new("core collection key is missing")
                        })?,
                    ));
                }
                outputs.push((value, removed_value));
            }
            Op::Swap { left, right } => {
                let left = integer(left)? as usize;
                let right = integer(right)? as usize;
                if left >= collection.entries.borrow().len()
                    || right >= collection.entries.borrow().len()
                {
                    return Err(InterpreterError::new(
                        "core collection swap is out of bounds",
                    ));
                }
                collection.entries.borrow_mut().swap(left, right);
                if !collection.core_hashes.borrow().is_empty() {
                    collection.core_hashes.borrow_mut().swap(left, right);
                }
            }
            Op::KeyAt { position, target } => {
                let position = integer(position)? as usize;
                let key = collection
                    .entries
                    .borrow()
                    .get(position)
                    .and_then(|entry| entry.0.clone())
                    .ok_or_else(|| {
                        InterpreterError::new("core collection key read is out of bounds")
                    })?;
                outputs.push((target, key));
            }
            Op::ValueAt { position, target } => {
                let position = integer(position)? as usize;
                let value = collection
                    .entries
                    .borrow()
                    .get(position)
                    .map(|entry| entry.1.clone())
                    .ok_or_else(|| {
                        InterpreterError::new("core collection value read is out of bounds")
                    })?;
                outputs.push((target, value));
            }
            Op::Exchange {
                position,
                value,
                previous,
                ..
            } => {
                let position = integer(position)? as usize;
                let replacement = self.current_frame_mut()?.locals[value.0]
                    .take()
                    .ok_or_else(|| {
                        InterpreterError::new("core collection transfers an ended local")
                    })?;
                let mut entries = collection.entries.borrow_mut();
                let entry = entries.get_mut(position).ok_or_else(|| {
                    InterpreterError::new("core collection replacement is out of bounds")
                })?;
                outputs.push((previous, std::mem::replace(&mut entry.1, replacement)));
            }
            Op::HashNext {
                hash,
                previous,
                target,
            } => {
                let hash = integer(hash)?;
                let previous = integer(previous)?;
                let start = if previous == u64::MAX {
                    0
                } else {
                    previous as usize + 1
                };
                let position = collection
                    .core_hashes
                    .borrow()
                    .iter()
                    .enumerate()
                    .skip(start)
                    .find_map(|(position, stored)| (*stored == hash).then_some(position as u64))
                    .unwrap_or(u64::MAX);
                outputs.push((target, int_value(position)));
            }
            Op::HashPosition { slot, target } => {
                let position = integer(slot)?;
                if position >= collection.entries.borrow().len() as u64 {
                    return Err(InterpreterError::new(
                        "core collection hash candidate is absent",
                    ));
                }
                outputs.push((target, int_value(position)));
            }
        }
        let function = function_in(self.program, self.current_frame()?.function)?;
        for (target, value) in outputs {
            let previous = assign_local(
                self.program,
                &function.locals,
                &mut self.current_frame_mut()?.locals,
                target,
                value,
            )?;
            if previous.is_some() && function.locals[target.0].owned {
                return Err(InterpreterError::new(
                    "core collection overwrites an owned result",
                ));
            }
        }
        Ok(None)
    }

    fn shared_interface_payload(
        &self,
        local: mir::LocalId,
    ) -> Result<Option<InterfaceCarrier>, InterpreterError> {
        let payload = match read_local(&self.current_frame()?.locals, local)? {
            LocalValue::SharedReference { control, .. } => control.borrow().payload.clone(),
            LocalValue::NullableSharedReference { control, .. } => control
                .as_ref()
                .and_then(|control| control.borrow().payload.clone()),
            LocalValue::SharedReferenceAccess { control, .. } => control.borrow().payload.clone(),
            LocalValue::NullableSharedReferenceAccess { control, .. } => control
                .as_ref()
                .and_then(|control| control.borrow().payload.clone()),
            _ => {
                return Err(InterpreterError::new(
                    "interface projection used another handle family",
                ));
            }
        };
        match payload {
            Some(LocalValue::Error(value)) => Ok(Some(value)),
            None => Ok(None),
            _ => Err(InterpreterError::new(
                "shared payload is not an interface carrier",
            )),
        }
    }

    fn shared_access_payload(&self, local: mir::LocalId) -> Result<LocalValue, InterpreterError> {
        let LocalValue::SharedReferenceAccess { control, .. } =
            read_local(&self.current_frame()?.locals, local)?
        else {
            return Err(InterpreterError::new(format!(
                "MIR local local{} is not a shared access object",
                local.0
            )));
        };
        control
            .borrow()
            .payload
            .clone()
            .ok_or_else(|| InterpreterError::new("shared access payload is no longer alive"))
    }

    fn byte_collection(&self, local: mir::LocalId) -> Result<Vec<u8>, InterpreterError> {
        let collection = self.collection_local(local)?;
        let definition = self
            .program
            .collection_types
            .get(collection.ty.0)
            .ok_or_else(|| InterpreterError::new("Bytes type does not exist"))?;
        if definition.kind != mir::CollectionKind::Bytes {
            return Err(InterpreterError::new(
                "MIR Bytes operation used another collection",
            ));
        }
        let bytes = collection
            .entries()
            .iter()
            .map(|(_, value)| match value {
                LocalValue::Scalar(mir::ScalarValue::Integer(value))
                    if value.ty == IntegerType::UInt8 =>
                {
                    Ok(value.unsigned_value() as u8)
                }
                _ => Err(InterpreterError::new(
                    "MIR Bytes contains a non-uint8 value",
                )),
            })
            .collect();
        bytes
    }

    fn push_byte_collection(
        &mut self,
        collection: mir::CollectionTypeId,
        bytes: &[u8],
    ) -> Result<(), InterpreterError> {
        let entries = bytes
            .iter()
            .map(|byte| {
                (
                    None,
                    LocalValue::Scalar(mir::ScalarValue::Integer(
                        IntegerValue::from_u128(IntegerType::UInt8, u128::from(*byte))
                            .expect("u8 always fits uint8"),
                    )),
                )
            })
            .collect();
        self.current_frame_mut()?
            .values
            .push(EvaluationValue::Collection(CollectionValue::new(
                collection, entries,
            )));
        Ok(())
    }

    /// The byte storage a region over `text` borrows. Strings are immutable,
    /// so one storage serves every region of the same string value; entries
    /// whose string has been released are reclaimed.
    fn string_region_storage(&mut self, text: &SharedString) -> Weak<RefCell<CollectionEntries>> {
        let identity = Rc::as_ptr(text) as *const u8 as usize;
        if let Some((string, entries)) = self.string_regions.get(&identity) {
            if string.upgrade().is_some_and(|live| Rc::ptr_eq(&live, text)) {
                return Rc::downgrade(entries);
            }
        }
        self.string_regions
            .retain(|_, (string, _)| string.strong_count() != 0);
        let entries = text
            .as_bytes()
            .iter()
            .map(|byte| {
                (
                    None,
                    LocalValue::Scalar(mir::ScalarValue::Integer(
                        IntegerValue::from_u128(IntegerType::UInt8, u128::from(*byte))
                            .expect("u8 always fits uint8"),
                    )),
                )
            })
            .collect();
        let entries = Rc::new(RefCell::new(entries));
        let weak = Rc::downgrade(&entries);
        self.string_regions
            .insert(identity, (Rc::downgrade(text), entries));
        weak
    }

    fn collection_position(
        &self,
        local: mir::LocalId,
        index: &LocalValue,
        positional: bool,
    ) -> Result<usize, CollectionAccessError> {
        let missing = |_: InterpreterError| CollectionAccessError::Catalogued("P1001");
        let definition = function_in(
            self.program,
            self.current_frame().map_err(missing)?.function,
        )
        .and_then(|function| local_in(function, local))
        .map_err(missing)?
        .ty
        .element_collection()
        .and_then(|collection| self.program.collection_types.get(collection.0))
        .ok_or(CollectionAccessError::Catalogued("P1001"))?;
        if definition.key.is_some() && !positional {
            self.collection_local(local)
                .map_err(missing)?
                .entries()
                .iter()
                .position(|(key, _)| key.as_ref() == Some(index))
                .ok_or(CollectionAccessError::Catalogued("P1312"))
        } else {
            let LocalValue::Scalar(mir::ScalarValue::Integer(index)) = index else {
                return Err(CollectionAccessError::Catalogued("P1001"));
            };
            let signed_index = index.signed_value() as i64;
            let length = self.element_count(local).map_err(missing)?;
            let Some(index) = usize::try_from(index.signed_value()).ok() else {
                return Err(CollectionAccessError::Bounds {
                    code: if definition.kind == mir::CollectionKind::Bytes {
                        "P1301"
                    } else {
                        "P1310"
                    },
                    index: signed_index,
                    length,
                });
            };
            (index < length)
                .then_some(index)
                .ok_or_else(|| CollectionAccessError::Bounds {
                    code: if definition.kind == mir::CollectionKind::Bytes {
                        "P1301"
                    } else {
                        "P1310"
                    },
                    index: signed_index,
                    length,
                })
        }
    }

    fn collection_value_at(
        &mut self,
        local: mir::LocalId,
        index: &LocalValue,
        transfer: bool,
        positional: bool,
    ) -> Result<LocalValue, CollectionAccessError> {
        let position = self.collection_position(local, index, positional)?;
        if transfer {
            self.collection_local(local)
                .map(|collection| collection.entries_mut().remove(position).1)
                .map_err(|_| CollectionAccessError::Catalogued("P1001"))
        } else {
            let value = self
                .element_at(local, position)
                .map_err(|_| CollectionAccessError::Catalogued("P1001"))?;
            // Copy and Move values both denote the selected slot when passed
            // as writable arguments. The weak place adds no storage owner.
            let place = self
                .place_for_collection_element(local, position)
                .map_err(|_| CollectionAccessError::Catalogued("P1001"))?;
            if let Some(place) = place {
                self.current_frame_mut()
                    .map_err(|_| CollectionAccessError::Catalogued("P1001"))?
                    .tasks
                    .push(EvaluationTask::SetResultPlace(place));
            }
            Ok(value)
        }
    }

    /// The typed array region `local` holds, when an element operation
    /// reaches a `T[]` through one (`mir::Type::element_collection`).
    fn element_region(
        &self,
        local: mir::LocalId,
    ) -> Result<Option<ByteRegionValue>, InterpreterError> {
        let function = function_in(self.program, self.current_frame()?.function)?;
        match local_in(function, local)?.ty {
            mir::Type::Region(region) if region.array.is_some() => {
                self.region_local(local).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// How many elements the collection or typed array region `local` has.
    fn element_count(&self, local: mir::LocalId) -> Result<usize, InterpreterError> {
        Ok(match self.element_region(local)? {
            Some(region) => region.length,
            None => self.collection_local(local)?.entries().len(),
        })
    }

    /// The element at `position` of the collection or typed array region
    /// `local`.
    fn element_at(
        &self,
        local: mir::LocalId,
        position: usize,
    ) -> Result<LocalValue, InterpreterError> {
        if let Some(region) = self.element_region(local)? {
            return self
                .region_elements(region, position, 1)?
                .pop()
                .ok_or_else(|| InterpreterError::new("a region holds its element"));
        }
        self.collection_local(local)?
            .entries()
            .get(position)
            .map(|(_, value)| value.clone())
            .ok_or_else(|| InterpreterError::new("a collection holds its element"))
    }

    /// The host place that holds the element at `index` of the collection
    /// or typed array region `local`. An element in its C layout, inside a
    /// foreign struct or foreign memory, has no place of its own.
    fn place_for_collection_element(
        &mut self,
        local: mir::LocalId,
        index: usize,
    ) -> Result<Option<InterpreterPlace>, InterpreterError> {
        if let Some(region) = self.element_region(local)? {
            return Ok(match region.source {
                Some(byte_region::RegionSource::Elements(base)) => Some(InterpreterPlace {
                    storage: InterpreterPlaceStorage::CollectionElement(CollectionElementPlace {
                        index: base.index + index,
                        ..base
                    }),
                    ty: base.ty,
                    payload_projection: None,
                }),
                _ => None,
            });
        }
        let collection = self.collection_local(local)?;
        let ty = self.program.collection_types[collection.ty.0].value;
        let entries = Rc::downgrade(&collection.entries);
        let (identity, generation) = self.register_borrowed_collection(entries);
        Ok(Some(InterpreterPlace {
            storage: InterpreterPlaceStorage::CollectionElement(CollectionElementPlace {
                collection: identity,
                generation,
                index,
                ty,
            }),
            ty,
            payload_projection: None,
        }))
    }

    fn register_borrowed_collection(
        &mut self,
        entries: Weak<RefCell<CollectionEntries>>,
    ) -> (usize, u64) {
        // A weak handle does not extend the owner's lifetime. Repeated reads
        // reuse its entry; newly borrowed owners reclaim expired entries.
        // Generations prevent an expired place from aliasing a later owner
        // whose allocation happens to reuse the same address.
        let identity = entries.as_ptr() as usize;
        let generation = if let Some(source) = self.borrowed_collections.get(&identity) {
            source.generation
        } else {
            self.borrowed_collections
                .retain(|_, source| source.entries.strong_count() != 0);
            let generation = self.next_borrowed_collection;
            self.next_borrowed_collection += 1;
            self.borrowed_collections.insert(
                identity,
                BorrowedCollection {
                    generation,
                    entries,
                },
            );
            generation
        };
        (identity, generation)
    }

    fn collection_element_storage(
        &self,
        place: CollectionElementPlace,
    ) -> Result<(SharedCollectionEntries, usize), InterpreterError> {
        let entries = self
            .borrowed_collections
            .get(&place.collection)
            .filter(|source| source.generation == place.generation)
            .and_then(|source| source.entries.upgrade())
            .ok_or_else(|| InterpreterError::new("borrowed collection owner is unavailable"))?;
        Ok((entries, place.index))
    }

    fn pop_collection_offset(&mut self) -> Result<usize, InterpreterError> {
        let value = self.pop_integer()?;
        usize::try_from(value.signed_value())
            .map_err(|_| InterpreterError::new("MIR collection offset is negative"))
    }

    fn collection_key_at(
        &self,
        local: mir::LocalId,
        offset: usize,
    ) -> Result<LocalValue, InterpreterError> {
        self.collection_local(local)?
            .entries()
            .get(offset)
            .and_then(|(key, _)| key.clone())
            .ok_or_else(|| InterpreterError::new("MIR dictionary key offset is out of bounds"))
    }

    fn drop_collection_local(&mut self, local: mir::LocalId) -> Result<(), InterpreterError> {
        let value = self
            .current_frame_mut()?
            .locals
            .get_mut(local.0)
            .ok_or_else(|| InterpreterError::new("collection local does not exist"))?
            .take();
        if let Some(LocalValue::Collection(collection)) = value {
            let mut drops = Vec::new();
            collect_owned_objects_from_collection(collection, &mut drops);
            for drop in drops {
                self.push_owned_drop_task(drop)?;
            }
        }
        Ok(())
    }

    fn clear_collection_local(&mut self, local: mir::LocalId) -> Result<(), InterpreterError> {
        let entries = {
            let collection = self.collection_local(local)?;
            collection.core_hashes.borrow_mut().clear();
            let entries = std::mem::take(&mut *collection.entries_mut());
            entries
        };
        let mut drops = Vec::new();
        collect_owned_objects_from_entries(entries, &mut drops);
        for drop in drops {
            self.push_owned_drop_task(drop)?;
        }
        Ok(())
    }

    fn drop_mixed_local(&mut self, local: mir::LocalId) -> Result<(), InterpreterError> {
        let value = self
            .current_frame_mut()?
            .locals
            .get_mut(local.0)
            .ok_or_else(|| InterpreterError::new("mixed local does not exist"))?
            .take();
        if let Some(value @ (LocalValue::Mixed(_) | LocalValue::NullableMixed(_))) = value {
            self.queue_value_drops(value)?;
        }
        Ok(())
    }

    fn error_descriptor(
        &self,
        descriptor: mir::ErrorDescriptorId,
    ) -> Result<&mir::ErrorDescriptor, InterpreterError> {
        self.program
            .error_descriptors
            .get(descriptor.0)
            .filter(|value| value.id == descriptor)
            .ok_or_else(|| InterpreterError::new("MIR Error descriptor does not exist"))
    }

    fn error_local(&self, local: mir::LocalId) -> Result<InterfaceCarrier, InterpreterError> {
        match read_local(&self.current_frame()?.locals, local)? {
            LocalValue::Error(value) => Ok(*value),
            _ => Err(InterpreterError::new(
                "MIR Error operation references another local type",
            )),
        }
    }

    fn nominal_local_parts(
        &mut self,
        local: mir::LocalId,
        transfer: bool,
    ) -> Result<Option<(usize, mir::ImplementingType)>, InterpreterError> {
        let value = read_local(&self.current_frame()?.locals, local)?;
        let mut mixed_owner = None;
        let mut interface_type = None;
        let object = if let Some((class, object)) = inline_value::nominal_parts(value)? {
            interface_type = Some(mir::ImplementingType::Class(class));
            object
        } else {
            match value {
                LocalValue::Class { object, .. } => Some(*object),
                LocalValue::NullableClass { object, .. } => *object,
                LocalValue::Error(value) => {
                    interface_type =
                        Some(self.program.interface_vtables[value.vtable.0].implementing_type);
                    Some(value.object)
                }
                LocalValue::NullableError { value, .. } => value.map(|value| {
                    interface_type =
                        Some(self.program.interface_vtables[value.vtable.0].implementing_type);
                    value.object
                }),
                LocalValue::Mixed(value) | LocalValue::NullableMixed(Some(value)) => match value {
                    MixedValue::Class {
                        object,
                        owner,
                        payload_owned,
                        ..
                    } => {
                        mixed_owner = Some((Rc::clone(owner), *payload_owned));
                        Some(*object)
                    }
                    MixedValue::Interface {
                        value,
                        owner,
                        payload_owned,
                        ..
                    } => {
                        mixed_owner = Some((Rc::clone(owner), *payload_owned));
                        interface_type =
                            Some(self.program.interface_vtables[value.vtable.0].implementing_type);
                        Some(value.object)
                    }
                    _ => None,
                },
                LocalValue::NullableMixed(None) => None,
                _ => {
                    return Err(InterpreterError::new(
                        "nominal projection has a non-nominal source",
                    ));
                }
            }
        };
        let parts = object
            .map(|object| {
                if let Some(mir::ImplementingType::Class(class)) = interface_type {
                    if class_in(self.program, class)?.inline_copy_type().is_some() {
                        return Ok((object, mir::ImplementingType::Class(class)));
                    }
                }
                if let Some(
                    implementing @ (mir::ImplementingType::Collection(_)
                    | mir::ImplementingType::CollectionIterator(_)),
                ) = interface_type
                {
                    return Ok((object, implementing));
                }
                self.heap
                    .get(&object)
                    .map(|value| (object, mir::ImplementingType::Class(value.class)))
                    .ok_or_else(|| {
                        InterpreterError::new("nominal projection uses a destroyed object")
                    })
            })
            .transpose()?;
        if transfer {
            self.current_frame_mut()?.locals[local.0] = None;
            if let Some((owner, payload_owned)) = mixed_owner {
                let claims = owner.get();
                owner.set(claims.saturating_sub(1));
                if claims != 1 || !payload_owned {
                    self.pending_panic = Some("P1321");
                    return Ok(None);
                }
            }
        }
        Ok(parts)
    }

    fn interface_class(
        &self,
        value: InterfaceCarrier,
    ) -> Result<crate::class_layout::ClassId, InterpreterError> {
        let table = self
            .program
            .interface_vtables
            .get(value.vtable.0)
            .ok_or_else(|| InterpreterError::new("MIR interface vtable does not exist"))?;
        match table.implementing_type {
            mir::ImplementingType::Class(class) => Ok(class),
            mir::ImplementingType::Collection(_) | mir::ImplementingType::CollectionIterator(_) => {
                Err(InterpreterError::new(
                    "MIR interface payload is not a class",
                ))
            }
        }
    }

    fn interface_error_metadata(
        &self,
        value: InterfaceCarrier,
    ) -> Result<&mir::ErrorDescriptor, InterpreterError> {
        let descriptor = self
            .program
            .interface_vtables
            .get(value.vtable.0)
            .and_then(|table| table.error_descriptor)
            .ok_or_else(|| {
                InterpreterError::new("MIR interface has no Error reporting metadata")
            })?;
        self.error_descriptor(descriptor)
    }

    fn io_error_progress(
        &self,
        error: InterfaceCarrier,
        bound: usize,
    ) -> Result<Option<usize>, InterpreterError> {
        let Some(property) = self
            .interface_error_metadata(error)?
            .io_transferred_byte_count_property
        else {
            return Ok(None);
        };
        let value = self
            .heap
            .get(&error.object)
            .and_then(|object| object.properties.get(property.index))
            .and_then(Option::as_ref)
            .ok_or_else(|| InterpreterError::new("owned IoError progress storage was released"))?;
        let LocalValue::NullableScalar { value, .. } = value else {
            return Err(InterpreterError::new(
                "IoError progress has another storage shape",
            ));
        };
        match value {
            None => Ok(None),
            Some(mir::ScalarValue::Integer(count)) => Ok(usize::try_from(count.signed_value())
                .ok()
                .filter(|count| *count <= bound)),
            _ => Err(InterpreterError::new(
                "IoError progress has another scalar type",
            )),
        }
    }

    fn take_error_local(
        &mut self,
        local: mir::LocalId,
    ) -> Result<InterfaceCarrier, InterpreterError> {
        let slot = self
            .current_frame_mut()?
            .locals
            .get_mut(local.0)
            .ok_or_else(|| InterpreterError::new("MIR Error local does not exist"))?;
        match slot.take() {
            Some(LocalValue::Error(value)) => Ok(value),
            Some(value) => {
                *slot = Some(value);
                Err(InterpreterError::new(
                    "MIR Error operation references another local type",
                ))
            }
            None => Err(InterpreterError::new(
                "MIR Error local was moved before use",
            )),
        }
    }

    fn drop_error_local(&mut self, local: mir::LocalId) -> Result<(), InterpreterError> {
        let value = self
            .current_frame_mut()?
            .locals
            .get_mut(local.0)
            .ok_or_else(|| InterpreterError::new("MIR Error local does not exist"))?
            .take();
        match value {
            Some(LocalValue::Error(value))
            | Some(LocalValue::NullableError {
                value: Some(value), ..
            }) => self.push_owned_drop_task(OwnedDrop::Error(value)),
            Some(LocalValue::NullableError { value: None, .. }) | None => Ok(()),
            Some(value) => {
                self.current_frame_mut()?.locals[local.0] = Some(value);
                Err(InterpreterError::new(
                    "MIR Error drop references another local type",
                ))
            }
        }
    }

    fn queue_value_drops(&mut self, value: LocalValue) -> Result<(), InterpreterError> {
        let mut drops = Vec::new();
        collect_owned_objects_from_value(value, &mut drops);
        for drop in drops {
            self.push_owned_drop_task(drop)?;
        }
        Ok(())
    }

    fn push_owned_drop_task(&mut self, drop: OwnedDrop) -> Result<(), InterpreterError> {
        let task = match drop {
            OwnedDrop::CollectionView(identity) => EvaluationTask::ReleaseCollectionView(identity),
            OwnedDrop::Class { object, class } => EvaluationTask::DropObject { object, class },
            OwnedDrop::Shared(control) => EvaluationTask::ReleaseShared(control),
            OwnedDrop::Weak(control) => EvaluationTask::ReleaseWeak(control),
            OwnedDrop::WritableShared(control) => EvaluationTask::ReleaseWritableShared(control),
            OwnedDrop::WritableWeak(control) => EvaluationTask::ReleaseWritableWeak(control),
            OwnedDrop::SharedAccess { control, writable } => {
                EvaluationTask::ReleaseSharedAccess { control, writable }
            }
            OwnedDrop::Error(value) => {
                match self.program.interface_vtables[value.vtable.0].implementing_type {
                    mir::ImplementingType::Class(class) => {
                        if let Some(ty) = class_in(self.program, class)?.inline_copy_type() {
                            EvaluationTask::ReleaseInlineValue(crate::inline_value::InlineValue {
                                ty,
                                bits: value.object as u128,
                            })
                        } else {
                            EvaluationTask::DropObject {
                                object: value.object,
                                class,
                            }
                        }
                    }
                    mir::ImplementingType::Collection(_) => {
                        let collection = self
                            .interface_collections
                            .remove(&value.object)
                            .ok_or_else(|| {
                                InterpreterError::new("collection interface was destroyed twice")
                            })?;
                        return self.queue_value_drops(LocalValue::Collection(collection));
                    }
                    mir::ImplementingType::CollectionIterator(_) => {
                        self.collection_iterators
                            .remove(&value.object)
                            .ok_or_else(|| {
                                InterpreterError::new("collection cursor was destroyed twice")
                            })?;
                        return Ok(());
                    }
                }
            }
            OwnedDrop::Function(value) => EvaluationTask::DropFunctionValue(value),
            OwnedDrop::Inline(value) => EvaluationTask::ReleaseInlineValue(value),
        };
        self.current_frame_mut()?.tasks.push(task);
        Ok(())
    }

    fn finish_entry(
        &self,
        entry: &mir::Function,
        outcome: FunctionOutcome,
    ) -> Result<InterpreterOutput, InterpreterError> {
        match (entry.return_type, outcome) {
            (
                mir::ReturnType::Value(mir::Type::Scalar(mir::ScalarType::Integer(
                    IntegerType::Int64,
                ))),
                FunctionOutcome::Value(LocalValue::Scalar(mir::ScalarValue::Integer(value))),
            ) if value.ty == IntegerType::Int64 => {
                let value = value.signed_value();
                if (0..=125).contains(&value) {
                    Ok(InterpreterOutput {
                        stdout: self.stdout.captured(),
                        stderr: self.stderr.captured(),
                        exit_status: value as i32,
                        runtime_diagnostic: None,
                    })
                } else {
                    Ok(self.runtime_panic_output_for_entry(
                        RuntimePanicEvent {
                            code: "P1111",
                            operation_span: entry.source_span,
                            primary_span: entry.source_span,
                            facts: vec![RuntimeFact {
                                name: doria_diagnostic_catalogue::PROCESS_STATUS_FACT.to_string(),
                                value: RuntimeFactValue::Signed(value as i64),
                            }],
                            explanation: None,
                        },
                        entry,
                    ))
                }
            }
            (mir::ReturnType::Void, FunctionOutcome::Void) => Ok(InterpreterOutput {
                stdout: self.stdout.captured(),
                stderr: self.stderr.captured(),
                exit_status: 0,
                runtime_diagnostic: None,
            }),
            (mir::ReturnType::Value(_), FunctionOutcome::Void) => Err(InterpreterError::new(
                "MIR scalar entry function returned void",
            )),
            (mir::ReturnType::Void, FunctionOutcome::Value(_)) => Err(InterpreterError::new(
                "MIR void entry function returned a scalar value",
            )),
            (mir::ReturnType::Value(ty), FunctionOutcome::Value(value)) => {
                Err(InterpreterError::new(format!(
                    "MIR entry must return int, but signature/value were {ty}/{}",
                    local_value_type(self.program, &value)
                )))
            }
            (_, FunctionOutcome::CheckedError(error)) => self.runtime_error_output(error, entry),
        }
    }

    fn runtime_error_output(
        &self,
        error: InterfaceCarrier,
        entry: &mir::Function,
    ) -> Result<InterpreterOutput, InterpreterError> {
        let descriptor = self.interface_error_metadata(error)?;
        let object = self.heap.get(&error.object).ok_or_else(|| {
            InterpreterError::new("escaping Error object was destroyed before reporting")
        })?;
        let message = object
            .properties
            .get(descriptor.message_property.index)
            .and_then(Option::as_ref)
            .and_then(|value| match value {
                LocalValue::String(value) => Some(value.to_string()),
                _ => None,
            })
            .ok_or_else(|| InterpreterError::new("escaping Error has no string message"))?;
        let origin = object
            .error_origin
            .and_then(|origin| self.program.error_origins.get(origin.0))
            .filter(|origin| origin.id == object.error_origin.expect("present above"));
        let (span, function) = origin
            .map(|origin| (origin.span, origin.callable.clone()))
            .unwrap_or((entry.source_span, entry.name.clone()));
        let mut facts = Vec::new();
        if let Some(property) = descriptor.io_transferred_byte_count_property {
            let transferred = object
                .properties
                .get(property.index)
                .and_then(Option::as_ref);
            match transferred {
                Some(LocalValue::NullableScalar {
                    ty: mir::ScalarType::Integer(IntegerType::Int64),
                    value: Some(mir::ScalarValue::Integer(value)),
                }) => facts.push(RuntimeFact {
                    name: doria_diagnostic_catalogue::IO_TRANSFERRED_BYTE_COUNT_FACT.to_string(),
                    value: RuntimeFactValue::Signed(value.signed_value() as i64),
                }),
                Some(LocalValue::NullableScalar {
                    ty: mir::ScalarType::Integer(IntegerType::Int64),
                    value: None,
                }) => {}
                _ => {
                    return Err(InterpreterError::new(
                        "escaping IoError has malformed transfer progress",
                    ));
                }
            }
        }
        let outcome = RuntimeOutcomeDetails {
            process_status: 70,
            termination_behavior: TerminationBehavior::PropagateWithCleanup,
            origin: RuntimeOutcomeOrigin {
                source: DiagnosticSource::Current,
                span,
                function: Some(function),
            },
            path: Vec::new(),
            facts,
            error_type: Some(descriptor.type_name.clone()),
        };
        let diagnostic = if let Some(assertion) = &descriptor.assertion {
            let string_fact = |index: usize| -> Result<String, InterpreterError> {
                object
                    .properties
                    .get(assertion.fact_properties[index].index)
                    .and_then(Option::as_ref)
                    .and_then(|value| match value {
                        LocalValue::String(value) => Some(value.to_string()),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        InterpreterError::new("escaping AssertionError has malformed string facts")
                    })
            };
            let bool_fact = |index: usize| -> Result<bool, InterpreterError> {
                object
                    .properties
                    .get(assertion.fact_properties[index].index)
                    .and_then(Option::as_ref)
                    .and_then(|value| match value {
                        LocalValue::Scalar(mir::ScalarValue::Bool(value)) => Some(*value),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        InterpreterError::new("escaping AssertionError has malformed bool facts")
                    })
            };
            let facts = vec![
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_MATCHER_FACT.to_string(),
                    value: RuntimeFactValue::StaticString(string_fact(0)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_NEGATED_FACT.to_string(),
                    value: RuntimeFactValue::Boolean(bool_fact(1)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_ACTUAL_PRESENT_FACT.to_string(),
                    value: RuntimeFactValue::Boolean(bool_fact(2)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_ACTUAL_TYPE_FACT.to_string(),
                    value: RuntimeFactValue::StaticString(string_fact(3)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_ACTUAL_PRESENTATION_FACT
                        .to_string(),
                    value: RuntimeFactValue::StaticString(string_fact(4)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_EXPECTED_PRESENT_FACT.to_string(),
                    value: RuntimeFactValue::Boolean(bool_fact(5)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_EXPECTED_TYPE_FACT.to_string(),
                    value: RuntimeFactValue::StaticString(string_fact(6)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_EXPECTED_PRESENTATION_FACT
                        .to_string(),
                    value: RuntimeFactValue::StaticString(string_fact(7)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_DIFFERENCE_PRESENT_FACT.to_string(),
                    value: RuntimeFactValue::Boolean(bool_fact(8)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_DIFFERENCE_FACT.to_string(),
                    value: RuntimeFactValue::StaticString(string_fact(9)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_USER_MESSAGE_PRESENT_FACT
                        .to_string(),
                    value: RuntimeFactValue::Boolean(bool_fact(10)?),
                },
                RuntimeFact {
                    name: doria_diagnostic_catalogue::ASSERTION_USER_MESSAGE_FACT.to_string(),
                    value: RuntimeFactValue::StaticString(string_fact(11)?),
                },
            ];
            let mut outcome = outcome;
            outcome.facts = facts;
            Diagnostic::runtime_assertion(message, span, outcome)
        } else {
            Diagnostic::runtime_error(descriptor.type_name.clone(), message, span, outcome)
        };
        let rendered = render_runtime_diagnostic(self.program, &diagnostic);
        let mut stderr = self.stderr.captured();
        stderr.extend_from_slice(rendered.as_bytes());
        stderr.push(b'\n');
        Ok(InterpreterOutput {
            stdout: self.stdout.captured(),
            stderr,
            exit_status: 70,
            runtime_diagnostic: Some(diagnostic),
        })
    }

    fn runtime_panic_step(&self, code: &'static str) -> Result<StepOutcome, InterpreterError> {
        self.runtime_panic_step_with_facts(code, Vec::new())
    }

    fn runtime_panic_step_at(
        &self,
        code: &'static str,
        span: Span,
    ) -> Result<StepOutcome, InterpreterError> {
        self.runtime_panic_step_with_facts_at(code, span, Vec::new())
    }

    fn collection_access_panic_step(
        &self,
        error: CollectionAccessError,
    ) -> Result<StepOutcome, InterpreterError> {
        let span = self
            .frames
            .last()
            .map_or(Span::default(), |frame| frame.active_panic_site);
        self.collection_access_panic_step_at(error, span)
    }

    fn collection_access_panic_step_at(
        &self,
        error: CollectionAccessError,
        span: Span,
    ) -> Result<StepOutcome, InterpreterError> {
        match error {
            CollectionAccessError::Catalogued(code) => self.runtime_panic_step_at(code, span),
            CollectionAccessError::Bounds {
                code,
                index,
                length,
            } => self.runtime_panic_step_with_facts_at(
                code,
                span,
                vec![
                    RuntimeFact {
                        name: doria_diagnostic_catalogue::INDEX_FACT.to_string(),
                        value: RuntimeFactValue::Signed(index),
                    },
                    RuntimeFact {
                        name: doria_diagnostic_catalogue::INDEXED_LENGTH_FACT.to_string(),
                        value: RuntimeFactValue::Unsigned(length as u64),
                    },
                ],
            ),
        }
    }

    fn shared_access_conflict_panic_step_at(
        &self,
        conflict: SharedAccessConflict,
        span: Span,
    ) -> Result<StepOutcome, InterpreterError> {
        self.runtime_panic_step_with_facts_at(
            "P1501",
            span,
            vec![RuntimeFact {
                name: doria_diagnostic_catalogue::SHARED_ACCESS_CONFLICT_REASON_FACT.to_string(),
                value: RuntimeFactValue::StaticString(conflict.reason().to_string()),
            }],
        )
    }

    fn runtime_panic_step_with_facts(
        &self,
        code: &'static str,
        facts: Vec<RuntimeFact>,
    ) -> Result<StepOutcome, InterpreterError> {
        let span = self
            .frames
            .last()
            .map_or(Span::default(), |frame| frame.active_panic_site);
        self.runtime_panic_step_with_facts_at(code, span, facts)
    }

    fn runtime_panic_step_with_facts_at(
        &self,
        code: &'static str,
        span: Span,
        facts: Vec<RuntimeFact>,
    ) -> Result<StepOutcome, InterpreterError> {
        Ok(StepOutcome::RuntimePanic(RuntimePanicEvent {
            code,
            operation_span: span,
            primary_span: span,
            facts,
            explanation: None,
        }))
    }

    fn runtime_panic_output(&self, mut event: RuntimePanicEvent) -> InterpreterOutput {
        let origin_index = self
            .frames
            .iter()
            .rposition(|frame| self.program.functions[frame.function.0].owns_diagnostic_frame());
        if let Some(frame) = self
            .frames
            .last()
            .filter(|frame| !self.program.functions[frame.function.0].owns_diagnostic_frame())
        {
            event.primary_span = frame.active_panic_site;
            event.operation_span = frame.active_panic_site;
        }
        let code = event.code;
        let primary_span = event.primary_span;
        let explanation = event.explanation;
        let origin_function = self
            .frames
            .get(origin_index.unwrap_or(self.frames.len()))
            .and_then(|frame| self.program.functions.get(frame.function.0))
            .map(|function| self.program.diagnostic_callable_name(function).into_owned());
        let mut path = Vec::with_capacity(self.frames.len());
        for reverse_index in 0..self.frames.len() {
            let frame_index = self.frames.len() - 1 - reverse_index;
            let frame = &self.frames[frame_index];
            let Some(function) = self.program.functions.get(frame.function.0) else {
                continue;
            };
            if function.owns_diagnostic_frame() {
                let span = if Some(frame_index) == origin_index {
                    event.operation_span
                } else {
                    self.frames[frame_index + 1]
                        .entered_from
                        .unwrap_or(function.source_span)
                };
                path.push(RuntimeOutcomeFrame {
                    function: self.program.diagnostic_callable_name(function).into_owned(),
                    source: DiagnosticSource::Current,
                    span,
                });
            }
            // C called this function: the frames below it are the foreign
            // call's, or none when it called outside any foreign call.
            match frame.foreign_caller {
                Some(Some(_)) => path.push(RuntimeOutcomeFrame {
                    function: crate::foreign::FOREIGN_CALL_FRAME.to_string(),
                    source: DiagnosticSource::Unavailable,
                    span: Span::default(),
                }),
                Some(None) => break,
                None => {}
            }
        }
        let outcome = RuntimeOutcomeDetails {
            process_status: 101,
            termination_behavior: TerminationBehavior::AbortWithoutCleanup,
            origin: RuntimeOutcomeOrigin {
                source: DiagnosticSource::Current,
                span: event.primary_span,
                function: origin_function,
            },
            path,
            facts: event.facts,
            error_type: None,
        };
        self.render_runtime_panic(code, primary_span, explanation, outcome)
    }

    fn runtime_panic_output_for_entry(
        &self,
        event: RuntimePanicEvent,
        entry: &mir::Function,
    ) -> InterpreterOutput {
        let code = event.code;
        let primary_span = event.primary_span;
        let explanation = event.explanation;
        let outcome = RuntimeOutcomeDetails {
            process_status: 101,
            termination_behavior: TerminationBehavior::AbortWithoutCleanup,
            origin: RuntimeOutcomeOrigin {
                source: DiagnosticSource::Current,
                span: event.primary_span,
                function: Some(self.program.diagnostic_callable_name(entry).into_owned()),
            },
            path: vec![RuntimeOutcomeFrame {
                function: self.program.diagnostic_callable_name(entry).into_owned(),
                source: DiagnosticSource::Current,
                span: event.operation_span,
            }],
            facts: event.facts,
            error_type: None,
        };
        self.render_runtime_panic(code, primary_span, explanation, outcome)
    }

    fn render_runtime_panic(
        &self,
        code: &'static str,
        primary_span: Span,
        explanation: Option<String>,
        outcome: RuntimeOutcomeDetails,
    ) -> InterpreterOutput {
        let mut diagnostic = Diagnostic::runtime_panic(code, primary_span, outcome);
        if let Some(explanation) = explanation {
            diagnostic.explanation = Some(explanation);
        }
        if code == "P1000" {
            let message = diagnostic
                .runtime_outcome
                .as_ref()
                .and_then(|outcome| outcome.facts.iter().find(|fact| fact.name == "message"))
                .and_then(|fact| match &fact.value {
                    RuntimeFactValue::StaticString(message) => Some(message.clone()),
                    _ => None,
                });
            if let Some(message) = message {
                diagnostic.notes.push(message);
            }
        }
        let rendered = render_runtime_diagnostic(self.program, &diagnostic);
        let mut stderr = Vec::new();
        stderr.extend_from_slice(&self.stderr.captured());
        stderr.extend_from_slice(rendered.as_bytes());
        stderr.push(b'\n');
        InterpreterOutput {
            stdout: self.stdout.captured(),
            stderr,
            exit_status: 101,
            runtime_diagnostic: Some(diagnostic),
        }
    }
}

fn render_runtime_diagnostic(program: &mir::Program, diagnostic: &Diagnostic) -> String {
    let sources = crate::source_map::SourceMap::from_ordered_records(
        program
            .sources
            .iter()
            .map(|source| crate::source_map::SourceRecord {
                identity: source.identity.clone(),
                package: source.package.clone(),
                display_path: source.display_path.clone(),
                canonical_path: None,
                content_fingerprint: String::new(),
                source: source.source.clone(),
            })
            .collect(),
    );
    crate::diagnostics::render_diagnostics_with_source_map(
        &sources,
        std::slice::from_ref(diagnostic),
        RenderOptions {
            format: DiagnosticFormat::Human,
            color: ColorChoice::Never,
            context_lines: 0,
            ..RenderOptions::default()
        },
    )
}

fn string_panic_event(
    error: StringError,
    _kind: mir::StringIntrinsicKind,
    operation_span: Span,
    argument_spans: &[Span],
    facts: Vec<RuntimeFact>,
    explanation: Option<String>,
) -> RuntimePanicEvent {
    let (code, argument) = match error {
        StringError::ResultTooLarge => ("P1205", None),
        StringError::SliceLengthNegative => ("P1201", Some(2)),
        StringError::RepetitionCountNegative => ("P1204", Some(1)),
        StringError::PaddingLengthNegative => ("P1202", Some(1)),
        StringError::PaddingTextEmpty => ("P1203", Some(2)),
    };
    RuntimePanicEvent {
        code,
        operation_span,
        primary_span: argument
            .and_then(|index| argument_spans.get(index).copied())
            .unwrap_or(operation_span),
        facts,
        explanation,
    }
}

pub fn render_debug_output(output: &InterpreterOutput) -> String {
    let stdout = if output.stdout.is_empty() {
        "stdout:\n".to_string()
    } else {
        format!("stdout: {}\n", String::from_utf8_lossy(&output.stdout))
    };
    if output.stderr.is_empty() {
        format!("exit_status: {}\n{stdout}", output.exit_status)
    } else {
        format!(
            "exit_status: {}\n{stdout}stderr: {}",
            output.exit_status,
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

fn eval_compare(
    op: mir::CompareOp,
    left: mir::ScalarValue,
    right: mir::ScalarValue,
) -> Result<bool, InterpreterError> {
    let result = match (left, right) {
        (mir::ScalarValue::Integer(left), mir::ScalarValue::Integer(right))
            if left.ty == right.ty =>
        {
            let ordering = left.compare(right);
            match op {
                mir::CompareOp::Equal => ordering.is_eq(),
                mir::CompareOp::NotEqual => !ordering.is_eq(),
                mir::CompareOp::Less => ordering.is_lt(),
                mir::CompareOp::LessEqual => !ordering.is_gt(),
                mir::CompareOp::Greater => ordering.is_gt(),
                mir::CompareOp::GreaterEqual => !ordering.is_lt(),
            }
        }
        (mir::ScalarValue::Float(left), mir::ScalarValue::Float(right)) if left.ty == right.ty => {
            match op {
                mir::CompareOp::Equal => left.compare_equal(right),
                mir::CompareOp::NotEqual => left.compare_not_equal(right),
                mir::CompareOp::Less => left.compare_less(right),
                mir::CompareOp::LessEqual => left.compare_less_equal(right),
                mir::CompareOp::Greater => left.compare_greater(right),
                mir::CompareOp::GreaterEqual => left.compare_greater_equal(right),
            }
        }
        (mir::ScalarValue::Bool(left), mir::ScalarValue::Bool(right)) => match op {
            mir::CompareOp::Equal => left == right,
            mir::CompareOp::NotEqual => left != right,
            mir::CompareOp::Less => !left && right,
            mir::CompareOp::LessEqual => !left || right,
            mir::CompareOp::Greater => left && !right,
            mir::CompareOp::GreaterEqual => left || !right,
        },
        (mir::ScalarValue::Enum(left), mir::ScalarValue::Enum(right))
            if left.enum_id == right.enum_id =>
        {
            match op {
                mir::CompareOp::Equal => left.case_id == right.case_id,
                mir::CompareOp::NotEqual => left.case_id != right.case_id,
                mir::CompareOp::Less
                | mir::CompareOp::LessEqual
                | mir::CompareOp::Greater
                | mir::CompareOp::GreaterEqual => {
                    return Err(InterpreterError::new(
                        "MIR enum values only support equality comparison",
                    ));
                }
            }
        }
        (mir::ScalarValue::Inline(left), mir::ScalarValue::Inline(right))
            if left.ty == right.ty =>
        {
            match op {
                mir::CompareOp::Equal => left.bits == right.bits,
                mir::CompareOp::NotEqual => left.bits != right.bits,
                _ => {
                    return Err(InterpreterError::new(
                        "MIR inline values only support equality comparison",
                    ));
                }
            }
        }
        _ => {
            return Err(InterpreterError::new(
                "MIR comparison operands have different scalar types",
            ));
        }
    };
    Ok(result)
}

fn equality_result(op: mir::CompareOp, equal: bool) -> Result<bool, InterpreterError> {
    match op {
        mir::CompareOp::Equal => Ok(equal),
        mir::CompareOp::NotEqual => Ok(!equal),
        mir::CompareOp::Less
        | mir::CompareOp::LessEqual
        | mir::CompareOp::Greater
        | mir::CompareOp::GreaterEqual => Err(InterpreterError::new(
            "MIR payload enums only support equality comparison",
        )),
    }
}

fn payload_enum_values_equal(
    program: &mir::Program,
    left: &PayloadEnumValue,
    right: &PayloadEnumValue,
) -> Result<bool, InterpreterError> {
    if left.ty != right.ty || left.case != right.case {
        return Ok(false);
    }
    let definition = program
        .enums
        .get(left.ty.id.0)
        .filter(|definition| definition.id == left.ty.id)
        .ok_or_else(|| InterpreterError::new("MIR payload enum definition does not exist"))?;
    let case = definition
        .cases
        .get(left.case.index)
        .filter(|case| case.id == left.case)
        .ok_or_else(|| InterpreterError::new("MIR payload enum case does not exist"))?;
    if left.fields.len() != case.payload.len() || right.fields.len() != case.payload.len() {
        return Err(InterpreterError::new(
            "MIR payload enum value has the wrong active field count",
        ));
    }
    for ((field, left), right) in case.payload.iter().zip(&left.fields).zip(&right.fields) {
        if !local_values_equal(program, field.ty, left, right)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn local_values_equal(
    program: &mir::Program,
    ty: mir::Type,
    left: &LocalValue,
    right: &LocalValue,
) -> Result<bool, InterpreterError> {
    match (ty, left, right) {
        (mir::Type::Scalar(_), LocalValue::Scalar(left), LocalValue::Scalar(right)) => {
            eval_compare(mir::CompareOp::Equal, *left, *right)
        }
        (mir::Type::String, LocalValue::String(left), LocalValue::String(right)) => {
            Ok(left.as_bytes() == right.as_bytes())
        }
        (
            mir::Type::NullableScalar(_),
            LocalValue::NullableScalar { value: left, .. },
            LocalValue::NullableScalar { value: right, .. },
        ) => match (left, right) {
            (None, None) => Ok(true),
            (Some(left), Some(right)) => eval_compare(mir::CompareOp::Equal, *left, *right),
            (None, Some(_)) | (Some(_), None) => Ok(false),
        },
        (
            mir::Type::NullableString,
            LocalValue::NullableString(left),
            LocalValue::NullableString(right),
        ) => Ok(left.as_ref().map(|value| value.as_bytes())
            == right.as_ref().map(|value| value.as_bytes())),
        (
            mir::Type::Class(_),
            LocalValue::Class { object: left, .. },
            LocalValue::Class { object: right, .. },
        ) => Ok(left == right),
        (
            mir::Type::NullableClass(_),
            LocalValue::NullableClass { object: left, .. },
            LocalValue::NullableClass { object: right, .. },
        ) => Ok(left == right),
        (mir::Type::Interface(_), LocalValue::Error(left), LocalValue::Error(right)) => {
            Ok(left == right)
        }
        (
            mir::Type::NullableInterface(_),
            LocalValue::NullableError { value: left, .. },
            LocalValue::NullableError { value: right, .. },
        ) => Ok(left == right),
        (
            mir::Type::Collection(collection) | mir::Type::NullableCollection(collection),
            LocalValue::Collection(left),
            LocalValue::Collection(right),
        ) if program
            .collection_types
            .get(collection.0)
            .is_some_and(|definition| definition.kind == mir::CollectionKind::Bytes) =>
        {
            Ok(left.present == right.present
                && (!left.present || left.entries().as_slice() == right.entries().as_slice()))
        }
        (
            mir::Type::PayloadEnum(_),
            LocalValue::PayloadEnum(left),
            LocalValue::PayloadEnum(right),
        ) => payload_enum_values_equal(program, left, right),
        (
            mir::Type::NullablePayloadEnum(_),
            LocalValue::NullablePayloadEnum { value: left, .. },
            LocalValue::NullablePayloadEnum { value: right, .. },
        ) => match (left, right) {
            (None, None) => Ok(true),
            (Some(left), Some(right)) => payload_enum_values_equal(program, left, right),
            (None, Some(_)) | (Some(_), None) => Ok(false),
        },
        _ => Err(InterpreterError::new(
            "MIR payload field does not support Doria equality",
        )),
    }
}

fn eval_unary(
    op: mir::IntegerUnaryOp,
    operand: IntegerValue,
) -> Result<IntegerValue, IntegerPanic> {
    match op {
        mir::IntegerUnaryOp::Negate => operand.checked_neg(),
        mir::IntegerUnaryOp::BitwiseNot => Ok(operand.bitwise_not()),
    }
}

fn eval_binary(
    op: mir::IntegerBinaryOp,
    left: IntegerValue,
    right: IntegerValue,
) -> Result<IntegerValue, IntegerPanic> {
    match op {
        mir::IntegerBinaryOp::Add => left.checked_add(right),
        mir::IntegerBinaryOp::Subtract => left.checked_sub(right),
        mir::IntegerBinaryOp::Multiply => left.checked_mul(right),
        mir::IntegerBinaryOp::Divide => left.divide(right),
        mir::IntegerBinaryOp::Remainder => left.remainder(right),
        mir::IntegerBinaryOp::ShiftLeft => left.shift_left(right),
        mir::IntegerBinaryOp::ShiftRight => left.shift_right(right),
        mir::IntegerBinaryOp::BitwiseAnd => Ok(left.bitwise_and(right)),
        mir::IntegerBinaryOp::BitwiseXor => Ok(left.bitwise_xor(right)),
        mir::IntegerBinaryOp::BitwiseOr => Ok(left.bitwise_or(right)),
    }
}

fn local_string(arguments: &[LocalValue], index: usize) -> Result<&str, InterpreterError> {
    match arguments.get(index) {
        Some(LocalValue::String(value)) => Ok(value.as_ref()),
        _ => Err(InterpreterError::new(format!(
            "String intrinsic argument {index} is not a string"
        ))),
    }
}

fn local_collection(
    arguments: &[LocalValue],
    index: usize,
) -> Result<&CollectionValue, InterpreterError> {
    match arguments.get(index) {
        Some(LocalValue::Collection(value)) => Ok(value),
        _ => Err(InterpreterError::new(format!(
            "String intrinsic argument {index} is not a collection"
        ))),
    }
}

fn local_int(arguments: &[LocalValue], index: usize) -> Result<i64, InterpreterError> {
    match arguments.get(index) {
        Some(LocalValue::Scalar(mir::ScalarValue::Integer(value)))
            if value.ty == IntegerType::Int64 =>
        {
            i64::try_from(value.signed_value()).map_err(|_| {
                InterpreterError::new(format!(
                    "String intrinsic argument {index} is outside Doria int range"
                ))
            })
        }
        _ => Err(InterpreterError::new(format!(
            "String intrinsic argument {index} is not an int"
        ))),
    }
}

fn assertion_collection_presentation(
    program: &mir::Program,
    collection: &CollectionValue,
    type_name: &str,
) -> Result<String, InterpreterError> {
    use std::fmt::Write as _;

    let definition = program
        .collection_types
        .get(collection.ty.0)
        .ok_or_else(|| InterpreterError::new("assertion collection type does not exist"))?;
    let entries = collection.entries();
    if definition.kind == mir::CollectionKind::Bytes {
        let mut result = format!("Bytes(length: {}, hex: \"", entries.len());
        for (index, (_, value)) in entries
            .iter()
            .take(crate::assertions::COLLECTION_PRESENTATION_ITEMS)
            .enumerate()
        {
            let LocalValue::Scalar(mir::ScalarValue::Integer(value)) = value else {
                return Err(InterpreterError::new(
                    "Bytes assertion presentation found a non-byte element",
                ));
            };
            if index != 0 {
                result.push(' ');
            }
            let _ = write!(result, "{:02x}", value.unsigned_value());
        }
        if entries.len() > crate::assertions::COLLECTION_PRESENTATION_ITEMS {
            result.push_str(" ...<truncated>");
        }
        result.push_str("\")");
        return Ok(crate::assertions::bound_text(result));
    }
    if definition.kind == mir::CollectionKind::PriorityQueue {
        return Ok(format!("{type_name}(count: {})", entries.len()));
    }

    let (opening, closing) = match definition.kind {
        mir::CollectionKind::TypedArray => ("[".to_string(), ']'),
        mir::CollectionKind::Dictionary
        | mir::CollectionKind::SortedDictionary
        | mir::CollectionKind::Set
        | mir::CollectionKind::SortedSet => {
            (format!("{type_name}(count: {}) {{", entries.len()), '}')
        }
        _ => (format!("{type_name}(count: {}) [", entries.len()), ']'),
    };
    let mut result = opening;
    for (index, (key, value)) in entries
        .iter()
        .take(crate::assertions::COLLECTION_PRESENTATION_ITEMS)
        .enumerate()
    {
        if index != 0 {
            result.push_str(", ");
        }
        if definition.kind.is_dictionary() {
            result.push_str(&assertion_local_value_presentation(
                program,
                key.as_ref().ok_or_else(|| {
                    InterpreterError::new("dictionary assertion presentation is missing a key")
                })?,
                definition.key.expect("dictionary has a key type"),
            )?);
            result.push_str(" => ");
        }
        result.push_str(&assertion_local_value_presentation(
            program,
            value,
            definition.value,
        )?);
    }
    if entries.len() > crate::assertions::COLLECTION_PRESENTATION_ITEMS {
        if !entries.is_empty() {
            result.push_str(", ");
        }
        result.push_str(crate::assertions::TRUNCATION_MARKER);
    }
    result.push(closing);
    Ok(crate::assertions::bound_text(result))
}

fn assertion_local_value_presentation(
    program: &mir::Program,
    value: &LocalValue,
    ty: mir::Type,
) -> Result<String, InterpreterError> {
    Ok(match value {
        LocalValue::Scalar(mir::ScalarValue::Enum(value)) => {
            assertion_enum_presentation(program, *value, ty)
        }
        LocalValue::Scalar(value) => display_scalar(*value)?,
        LocalValue::String(value) => crate::assertions::quote_string(value),
        LocalValue::NullableScalar { value: None, .. }
        | LocalValue::NullableString(None)
        | LocalValue::NullableMixed(None)
        | LocalValue::NullableError { value: None, .. }
        | LocalValue::NullableClass { object: None, .. }
        | LocalValue::NullableSharedReference { control: None, .. }
        | LocalValue::NullableWeakReference { control: None, .. }
        | LocalValue::NullableWritableSharedReference { control: None, .. }
        | LocalValue::NullableWritableWeakReference { control: None, .. }
        | LocalValue::NullableSharedReferenceAccess { control: None, .. }
        | LocalValue::NullablePayloadEnum { value: None, .. }
        | LocalValue::NullableForeignAggregate { value: None, .. }
        | LocalValue::NullableFunction { value: None, .. } => "null".to_string(),
        LocalValue::NullableScalar {
            value: Some(mir::ScalarValue::Enum(value)),
            ..
        } => assertion_enum_presentation(program, *value, ty),
        LocalValue::NullableScalar {
            value: Some(value), ..
        } => display_scalar(*value)?,
        LocalValue::NullableString(Some(value)) => crate::assertions::quote_string(value),
        _ => format!("<{ty}>"),
    })
}

fn assertion_enum_presentation(
    program: &mir::Program,
    value: crate::enums::EnumValue,
    ty: mir::Type,
) -> String {
    program
        .enums
        .iter()
        .find(|definition| definition.id == value.enum_id)
        .and_then(|definition| {
            definition
                .cases
                .iter()
                .find(|case| case.id == value.case_id)
                .map(|case| format!("{}::{}", definition.name, case.name))
        })
        .unwrap_or_else(|| format!("<{ty}>"))
}

fn local_nullable_int(
    arguments: &[LocalValue],
    index: usize,
) -> Result<Option<i64>, InterpreterError> {
    match arguments.get(index) {
        Some(LocalValue::NullableScalar {
            ty: mir::ScalarType::Integer(IntegerType::Int64),
            value: None,
        }) => Ok(None),
        Some(LocalValue::NullableScalar {
            ty: mir::ScalarType::Integer(IntegerType::Int64),
            value: Some(mir::ScalarValue::Integer(value)),
        }) => i64::try_from(value.signed_value()).map(Some).map_err(|_| {
            InterpreterError::new(format!(
                "String intrinsic argument {index} is outside Doria int range"
            ))
        }),
        _ => Err(InterpreterError::new(format!(
            "String intrinsic argument {index} is not a nullable int"
        ))),
    }
}

fn collection_result_id(ty: mir::Type) -> Result<mir::CollectionTypeId, InterpreterError> {
    match ty {
        mir::Type::Collection(collection) => Ok(collection),
        _ => Err(InterpreterError::new(
            "String intrinsic result is not a collection",
        )),
    }
}

fn collection_bytes(collection: &CollectionValue) -> Result<Vec<u8>, InterpreterError> {
    collection
        .entries()
        .iter()
        .map(|(_, value)| match value {
            LocalValue::Scalar(mir::ScalarValue::Integer(value))
                if value.ty == IntegerType::UInt8 =>
            {
                u8::try_from(value.unsigned_value())
                    .map_err(|_| InterpreterError::new("MIR Bytes value is outside uint8 range"))
            }
            _ => Err(InterpreterError::new(
                "String intrinsic Bytes argument contains a non-uint8 value",
            )),
        })
        .collect()
}

fn typed_null_value(ty: mir::Type) -> Result<LocalValue, InterpreterError> {
    let value = match ty {
        mir::Type::Mixed => LocalValue::Mixed(MixedValue::Null),
        mir::Type::NullableScalar(ty) => LocalValue::NullableScalar { ty, value: None },
        mir::Type::NullableString => LocalValue::NullableString(None),
        mir::Type::NullableMixed => LocalValue::NullableMixed(None),
        mir::Type::NullableInterface(interface) => LocalValue::NullableError {
            interface,
            value: None,
        },
        mir::Type::NullableClass(class) => LocalValue::NullableClass {
            object: None,
            class,
        },
        mir::Type::NullableSharedReference(class) => LocalValue::NullableSharedReference {
            control: None,
            class,
        },
        mir::Type::NullableWeakReference(class) => LocalValue::NullableWeakReference {
            control: None,
            class,
        },
        mir::Type::NullableWritableSharedReference(payload) => {
            LocalValue::NullableWritableSharedReference {
                control: None,
                payload,
            }
        }
        mir::Type::NullableWritableWeakReference(payload) => {
            LocalValue::NullableWritableWeakReference {
                control: None,
                payload,
            }
        }
        mir::Type::NullableReadonlySharedReferenceAccess(payload)
        | mir::Type::NullableWritableSharedReferenceAccess(payload) => {
            LocalValue::NullableSharedReferenceAccess {
                control: None,
                payload,
                writable: matches!(ty, mir::Type::NullableWritableSharedReferenceAccess(_)),
            }
        }
        mir::Type::NullableCollection(collection) => {
            LocalValue::Collection(CollectionValue::nullable(collection, None))
        }
        mir::Type::NullableRegion(kind) => LocalValue::ByteRegion(ByteRegionValue::absent(kind)),
        mir::Type::NullablePayloadEnum(ty) => LocalValue::NullablePayloadEnum { ty, value: None },
        mir::Type::NullableForeignAggregate(ty) => {
            LocalValue::NullableForeignAggregate { ty, value: None }
        }
        mir::Type::NullableFunction(function_type) => LocalValue::NullableFunction {
            function_type,
            value: None,
        },
        _ => {
            return Err(InterpreterError::new(
                "null result does not have nullable type",
            ));
        }
    };
    Ok(value)
}

fn is_absent_nullable_value(value: &LocalValue) -> bool {
    match value {
        LocalValue::NullableScalar { value: None, .. }
        | LocalValue::Mixed(MixedValue::Null)
        | LocalValue::NullableMixed(Some(MixedValue::Null))
        | LocalValue::NullableString(None)
        | LocalValue::NullableMixed(None)
        | LocalValue::NullableError { value: None, .. }
        | LocalValue::NullableClass { object: None, .. }
        | LocalValue::NullableSharedReference { control: None, .. }
        | LocalValue::NullableWeakReference { control: None, .. }
        | LocalValue::NullableWritableSharedReference { control: None, .. }
        | LocalValue::NullableWritableWeakReference { control: None, .. }
        | LocalValue::NullableSharedReferenceAccess { control: None, .. }
        | LocalValue::NullablePayloadEnum { value: None, .. }
        | LocalValue::NullableForeignAggregate { value: None, .. }
        | LocalValue::NullableFunction { value: None, .. } => true,
        LocalValue::Collection(value) => value.nullable && !value.present,
        LocalValue::ByteRegion(value) => value.nullable && value.source.is_none(),
        _ => false,
    }
}

fn local_value_type(program: &mir::Program, value: &LocalValue) -> mir::Type {
    match value {
        LocalValue::ByteRegion(value) => value.ty(),
        LocalValue::Scalar(value) => mir::Type::Scalar(value.ty()),
        LocalValue::String(_) => mir::Type::String,
        LocalValue::Mixed(_) => mir::Type::Mixed,
        LocalValue::NullableScalar { ty, .. } => mir::Type::NullableScalar(*ty),
        LocalValue::NullableString(_) => mir::Type::NullableString,
        LocalValue::NullableMixed(_) => mir::Type::NullableMixed,
        LocalValue::Error(value) => {
            mir::Type::Interface(program.interface_vtables[value.vtable.0].interface)
        }
        LocalValue::NullableError { interface, .. } => mir::Type::NullableInterface(*interface),
        LocalValue::Class { class, .. } => mir::Type::Class(*class),
        LocalValue::NullableClass { class, .. } => mir::Type::NullableClass(*class),
        LocalValue::SharedReference { class, .. } => mir::Type::SharedReference(*class),
        LocalValue::WeakReference { class, .. } => mir::Type::WeakReference(*class),
        LocalValue::NullableSharedReference { class, .. } => {
            mir::Type::NullableSharedReference(*class)
        }
        LocalValue::NullableWeakReference { class, .. } => mir::Type::NullableWeakReference(*class),
        LocalValue::WritableSharedReference { payload, .. } => {
            mir::Type::WritableSharedReference(*payload)
        }
        LocalValue::WritableWeakReference { payload, .. } => {
            mir::Type::WritableWeakReference(*payload)
        }
        LocalValue::NullableWritableSharedReference { payload, .. } => {
            mir::Type::NullableWritableSharedReference(*payload)
        }
        LocalValue::NullableWritableWeakReference { payload, .. } => {
            mir::Type::NullableWritableWeakReference(*payload)
        }
        LocalValue::SharedReferenceAccess {
            payload, writable, ..
        } => {
            if *writable {
                mir::Type::WritableSharedReferenceAccess(*payload)
            } else {
                mir::Type::ReadonlySharedReferenceAccess(*payload)
            }
        }
        LocalValue::NullableSharedReferenceAccess {
            payload, writable, ..
        } => {
            if *writable {
                mir::Type::NullableWritableSharedReferenceAccess(*payload)
            } else {
                mir::Type::NullableReadonlySharedReferenceAccess(*payload)
            }
        }
        LocalValue::Collection(value) => {
            if value.nullable {
                mir::Type::NullableCollection(value.ty)
            } else {
                mir::Type::Collection(value.ty)
            }
        }
        LocalValue::PayloadEnum(value) => mir::Type::PayloadEnum(value.ty),
        LocalValue::NullablePayloadEnum { ty, .. } => mir::Type::NullablePayloadEnum(*ty),
        LocalValue::ForeignAggregate(value) => mir::Type::ForeignAggregate(value.ty),
        LocalValue::NullableForeignAggregate { ty, .. } => mir::Type::NullableForeignAggregate(*ty),
        LocalValue::Function(value) => mir::Type::Function(value.function_type),
        LocalValue::NullableFunction { function_type, .. } => {
            mir::Type::NullableFunction(*function_type)
        }
        LocalValue::ClosureEnvironment(value) => {
            mir::Type::ClosureEnvironment(value.as_ref().map(|environment| environment.layout))
        }
    }
}

fn local_value_matches_type(
    program: &mir::Program,
    expected: mir::Type,
    value: &LocalValue,
) -> bool {
    match (expected, value) {
        (mir::Type::Class(expected), LocalValue::Class { class, .. })
        | (mir::Type::NullableClass(expected), LocalValue::NullableClass { class, .. }) => {
            class_is_subtype(program, *class, expected)
        }
        _ => local_value_type(program, value) == expected,
    }
}

fn writable_payload_type(payload: mir::SharedPayload) -> mir::Type {
    payload.ty()
}

fn non_nullable_type(ty: mir::Type) -> Option<mir::Type> {
    match ty {
        mir::Type::NullableRegion(kind) => Some(mir::Type::Region(kind)),
        mir::Type::NullableScalar(ty) => Some(mir::Type::Scalar(ty)),
        mir::Type::NullableString => Some(mir::Type::String),
        mir::Type::NullableMixed => Some(mir::Type::Mixed),
        mir::Type::NullableInterface(interface) => Some(mir::Type::Interface(interface)),
        mir::Type::NullableClass(class) => Some(mir::Type::Class(class)),
        mir::Type::NullableSharedReference(class) => Some(mir::Type::SharedReference(class)),
        mir::Type::NullableWeakReference(class) => Some(mir::Type::WeakReference(class)),
        mir::Type::NullableWritableSharedReference(payload) => {
            Some(mir::Type::WritableSharedReference(payload))
        }
        mir::Type::NullableWritableWeakReference(payload) => {
            Some(mir::Type::WritableWeakReference(payload))
        }
        mir::Type::NullableCollection(collection) => Some(mir::Type::Collection(collection)),
        mir::Type::NullablePayloadEnum(payload) => Some(mir::Type::PayloadEnum(payload)),
        mir::Type::NullableForeignAggregate(aggregate) => {
            Some(mir::Type::ForeignAggregate(aggregate))
        }
        mir::Type::NullableFunction(function_type) => Some(mir::Type::Function(function_type)),
        mir::Type::Collection(_) => None,
        _ => None,
    }
}

fn owned_object(value: &LocalValue) -> Option<(usize, crate::class_layout::ClassId)> {
    match value {
        LocalValue::Class { object, class }
        | LocalValue::NullableClass {
            object: Some(object),
            class,
        } => Some((*object, *class)),
        LocalValue::Mixed(MixedValue::Class {
            object,
            class,
            owner,
            payload_owned,
        })
        | LocalValue::NullableMixed(Some(MixedValue::Class {
            object,
            class,
            owner,
            payload_owned,
        })) => {
            let claims = owner.get();
            if claims == 0 {
                None
            } else {
                owner.set(claims - 1);
                (claims == 1 && *payload_owned).then_some((*object, *class))
            }
        }
        _ => None,
    }
}

fn retain_mixed_claim(value: &mut MixedValue, ownership: mir::MixedOwnership) {
    if ownership == mir::MixedOwnership::Owned {
        return;
    }
    match value {
        MixedValue::Class { owner, .. }
        | MixedValue::PayloadEnum { owner, .. }
        | MixedValue::Interface { owner, .. }
        | MixedValue::Function { owner, .. } => {
            owner.set(owner.get().saturating_add(1));
        }
        MixedValue::Null
        | MixedValue::Scalar { .. }
        | MixedValue::String(_)
        | MixedValue::ForeignAggregate(_) => {}
    }
}

fn collect_owned_objects_from_collection(collection: CollectionValue, drops: &mut Vec<OwnedDrop>) {
    drops.push(OwnedDrop::CollectionView(
        Rc::as_ptr(&collection.entries) as usize
    ));
    collect_owned_objects_from_entries(collection.entries().iter().cloned(), drops);
}

fn collect_owned_objects_from_entries(
    entries: impl IntoIterator<Item = (Option<LocalValue>, LocalValue)>,
    drops: &mut Vec<OwnedDrop>,
) {
    for (key, value) in entries {
        if let Some(key) = key {
            collect_owned_objects_from_value(key, drops);
        }
        collect_owned_objects_from_value(value, drops);
    }
}

fn collect_owned_objects_from_value(value: LocalValue, drops: &mut Vec<OwnedDrop>) {
    match value {
        LocalValue::Scalar(mir::ScalarValue::Inline(value))
        | LocalValue::NullableScalar {
            value: Some(mir::ScalarValue::Inline(value)),
            ..
        } if value.ty.requires_owned_cleanup() => drops.push(OwnedDrop::Inline(value)),
        LocalValue::ByteRegion(_) => {}
        LocalValue::Error(value)
        | LocalValue::NullableError {
            value: Some(value), ..
        } => drops.push(OwnedDrop::Error(value)),
        LocalValue::NullableError { value: None, .. } => {}
        LocalValue::SharedReference { control, .. } => drops.push(OwnedDrop::Shared(control)),
        LocalValue::WeakReference { control, .. } => drops.push(OwnedDrop::Weak(control)),
        LocalValue::NullableSharedReference {
            control: Some(control),
            ..
        } => drops.push(OwnedDrop::Shared(control)),
        LocalValue::NullableWeakReference {
            control: Some(control),
            ..
        } => drops.push(OwnedDrop::Weak(control)),
        LocalValue::WritableSharedReference { control, .. } => {
            drops.push(OwnedDrop::WritableShared(control))
        }
        LocalValue::WritableWeakReference { control, .. } => {
            drops.push(OwnedDrop::WritableWeak(control))
        }
        LocalValue::NullableWritableSharedReference {
            control: Some(control),
            ..
        } => drops.push(OwnedDrop::WritableShared(control)),
        LocalValue::NullableWritableWeakReference {
            control: Some(control),
            ..
        } => drops.push(OwnedDrop::WritableWeak(control)),
        LocalValue::SharedReferenceAccess {
            control, writable, ..
        } => drops.push(OwnedDrop::SharedAccess { control, writable }),
        LocalValue::NullableSharedReferenceAccess {
            control: Some(control),
            writable,
            ..
        } => drops.push(OwnedDrop::SharedAccess { control, writable }),
        LocalValue::Collection(collection) => {
            collect_owned_objects_from_collection(collection, drops)
        }
        LocalValue::PayloadEnum(value) => {
            // Drop tasks execute LIFO, so declaration order here produces the
            // required reverse-field destruction order.
            let PayloadEnumValue {
                fields,
                moved_fields,
                ..
            } = value;
            for (index, field) in fields.into_iter().enumerate() {
                if !moved_fields[index] {
                    collect_owned_objects_from_value(field, drops);
                }
            }
        }
        LocalValue::NullablePayloadEnum {
            value: Some(value), ..
        } => {
            let PayloadEnumValue {
                fields,
                moved_fields,
                ..
            } = value;
            for (index, field) in fields.into_iter().enumerate() {
                if !moved_fields[index] {
                    collect_owned_objects_from_value(field, drops);
                }
            }
        }
        LocalValue::NullablePayloadEnum { value: None, .. } => {}
        LocalValue::Function(value) => drops.push(OwnedDrop::Function(value)),
        LocalValue::NullableFunction {
            value: Some(value), ..
        } => drops.push(OwnedDrop::Function(value)),
        LocalValue::NullableFunction { value: None, .. } | LocalValue::ClosureEnvironment(_) => {}
        LocalValue::Mixed(MixedValue::PayloadEnum {
            value,
            owner,
            payload_owned,
        })
        | LocalValue::NullableMixed(Some(MixedValue::PayloadEnum {
            value,
            owner,
            payload_owned,
        })) => {
            let claims = owner.get();
            if claims != 0 {
                owner.set(claims - 1);
                if claims == 1 && payload_owned {
                    let PayloadEnumValue {
                        fields,
                        moved_fields,
                        ..
                    } = *value;
                    for (index, field) in fields.into_iter().enumerate() {
                        if !moved_fields[index] {
                            collect_owned_objects_from_value(field, drops);
                        }
                    }
                }
            }
        }
        LocalValue::Mixed(MixedValue::Interface {
            value,
            owner,
            payload_owned,
            ..
        })
        | LocalValue::NullableMixed(Some(MixedValue::Interface {
            value,
            owner,
            payload_owned,
            ..
        })) => {
            let claims = owner.get();
            if claims != 0 {
                owner.set(claims - 1);
                if claims == 1 && payload_owned {
                    drops.push(OwnedDrop::Error(value));
                }
            }
        }
        LocalValue::Mixed(MixedValue::Function {
            value,
            owner,
            payload_owned,
        })
        | LocalValue::NullableMixed(Some(MixedValue::Function {
            value,
            owner,
            payload_owned,
        })) => {
            let claims = owner.get();
            if claims != 0 {
                owner.set(claims - 1);
                if claims == 1 && payload_owned {
                    drops.push(OwnedDrop::Function(value));
                }
            }
        }
        value => {
            if let Some((object, class)) = owned_object(&value) {
                drops.push(OwnedDrop::Class { object, class });
            }
        }
    }
}

fn collection_values_equal(ty: mir::Type, left: &LocalValue, right: &LocalValue) -> bool {
    match (ty, left, right) {
        (
            mir::Type::NullableScalar(payload),
            LocalValue::NullableScalar {
                value: Some(left), ..
            },
            LocalValue::Scalar(right),
        )
        | (
            mir::Type::NullableScalar(payload),
            LocalValue::Scalar(right),
            LocalValue::NullableScalar {
                value: Some(left), ..
            },
        ) => scalar_collection_values_equal(payload, *left, *right),
        (
            mir::Type::NullableString,
            LocalValue::NullableString(Some(left)),
            LocalValue::String(right),
        )
        | (
            mir::Type::NullableString,
            LocalValue::String(right),
            LocalValue::NullableString(Some(left)),
        ) => left == right,
        (
            mir::Type::NullableMixed,
            LocalValue::NullableMixed(Some(left)),
            LocalValue::Mixed(right),
        )
        | (
            mir::Type::NullableMixed,
            LocalValue::Mixed(right),
            LocalValue::NullableMixed(Some(left)),
        ) => left == right,
        (
            mir::Type::NullableInterface(_),
            LocalValue::NullableError {
                value: Some(left), ..
            },
            LocalValue::Error(right),
        )
        | (
            mir::Type::NullableInterface(_),
            LocalValue::Error(right),
            LocalValue::NullableError {
                value: Some(left), ..
            },
        ) => left == right,
        (
            mir::Type::NullableClass(class),
            LocalValue::NullableClass {
                object: Some(left),
                class: left_class,
            },
            LocalValue::Class {
                object: right,
                class: right_class,
            },
        )
        | (
            mir::Type::NullableClass(class),
            LocalValue::Class {
                object: right,
                class: right_class,
            },
            LocalValue::NullableClass {
                object: Some(left),
                class: left_class,
            },
        ) => left == right && *left_class == class && *right_class == class,
        (
            mir::Type::NullableSharedReference(class),
            LocalValue::NullableSharedReference {
                control: Some(left),
                class: left_class,
            },
            LocalValue::SharedReference {
                control: right,
                class: right_class,
            },
        )
        | (
            mir::Type::NullableSharedReference(class),
            LocalValue::SharedReference {
                control: right,
                class: right_class,
            },
            LocalValue::NullableSharedReference {
                control: Some(left),
                class: left_class,
            },
        ) => left == right && *left_class == class && *right_class == class,
        (
            mir::Type::NullableWeakReference(class),
            LocalValue::NullableWeakReference {
                control: Some(left),
                class: left_class,
            },
            LocalValue::WeakReference {
                control: right,
                class: right_class,
            },
        )
        | (
            mir::Type::NullableWeakReference(class),
            LocalValue::WeakReference {
                control: right,
                class: right_class,
            },
            LocalValue::NullableWeakReference {
                control: Some(left),
                class: left_class,
            },
        ) => left == right && *left_class == class && *right_class == class,
        (
            mir::Type::NullableWritableSharedReference(payload),
            LocalValue::NullableWritableSharedReference {
                control: Some(left),
                payload: left_payload,
            },
            LocalValue::WritableSharedReference {
                control: right,
                payload: right_payload,
            },
        )
        | (
            mir::Type::NullableWritableSharedReference(payload),
            LocalValue::WritableSharedReference {
                control: right,
                payload: right_payload,
            },
            LocalValue::NullableWritableSharedReference {
                control: Some(left),
                payload: left_payload,
            },
        ) => left == right && *left_payload == payload && *right_payload == payload,
        (
            mir::Type::NullableWritableWeakReference(payload),
            LocalValue::NullableWritableWeakReference {
                control: Some(left),
                payload: left_payload,
            },
            LocalValue::WritableWeakReference {
                control: right,
                payload: right_payload,
            },
        )
        | (
            mir::Type::NullableWritableWeakReference(payload),
            LocalValue::WritableWeakReference {
                control: right,
                payload: right_payload,
            },
            LocalValue::NullableWritableWeakReference {
                control: Some(left),
                payload: left_payload,
            },
        ) => left == right && *left_payload == payload && *right_payload == payload,
        (
            mir::Type::NullableReadonlySharedReferenceAccess(payload),
            LocalValue::NullableSharedReferenceAccess {
                control: Some(left),
                payload: left_payload,
                writable: false,
            },
            LocalValue::SharedReferenceAccess {
                control: right,
                payload: right_payload,
                writable: false,
            },
        )
        | (
            mir::Type::NullableReadonlySharedReferenceAccess(payload),
            LocalValue::SharedReferenceAccess {
                control: right,
                payload: right_payload,
                writable: false,
            },
            LocalValue::NullableSharedReferenceAccess {
                control: Some(left),
                payload: left_payload,
                writable: false,
            },
        )
        | (
            mir::Type::NullableWritableSharedReferenceAccess(payload),
            LocalValue::NullableSharedReferenceAccess {
                control: Some(left),
                payload: left_payload,
                writable: true,
            },
            LocalValue::SharedReferenceAccess {
                control: right,
                payload: right_payload,
                writable: true,
            },
        )
        | (
            mir::Type::NullableWritableSharedReferenceAccess(payload),
            LocalValue::SharedReferenceAccess {
                control: right,
                payload: right_payload,
                writable: true,
            },
            LocalValue::NullableSharedReferenceAccess {
                control: Some(left),
                payload: left_payload,
                writable: true,
            },
        ) => left == right && *left_payload == payload && *right_payload == payload,
        (
            mir::Type::NullablePayloadEnum(payload),
            LocalValue::NullablePayloadEnum {
                ty: left_ty,
                value: Some(left),
            },
            LocalValue::PayloadEnum(right),
        )
        | (
            mir::Type::NullablePayloadEnum(payload),
            LocalValue::PayloadEnum(right),
            LocalValue::NullablePayloadEnum {
                ty: left_ty,
                value: Some(left),
            },
        ) => left == right && *left_ty == payload && right.ty == payload,
        (
            mir::Type::NullableFunction(function_type),
            LocalValue::NullableFunction {
                function_type: left_type,
                value: Some(left),
            },
            LocalValue::Function(right),
        )
        | (
            mir::Type::NullableFunction(function_type),
            LocalValue::Function(right),
            LocalValue::NullableFunction {
                function_type: left_type,
                value: Some(left),
            },
        ) => left == right && *left_type == function_type && right.function_type == function_type,
        (
            mir::Type::Scalar(mir::ScalarType::Float(FloatType::Float32)),
            LocalValue::Scalar(mir::ScalarValue::Float(left)),
            LocalValue::Scalar(mir::ScalarValue::Float(right)),
        ) => left.as_f32() == right.as_f32(),
        (
            mir::Type::Scalar(mir::ScalarType::Float(FloatType::Float64)),
            LocalValue::Scalar(mir::ScalarValue::Float(left)),
            LocalValue::Scalar(mir::ScalarValue::Float(right)),
        ) => left.as_f64() == right.as_f64(),
        _ => left == right,
    }
}

fn scalar_collection_values_equal(
    ty: mir::ScalarType,
    left: mir::ScalarValue,
    right: mir::ScalarValue,
) -> bool {
    match (ty, left, right) {
        (
            mir::ScalarType::Float(FloatType::Float32),
            mir::ScalarValue::Float(left),
            mir::ScalarValue::Float(right),
        ) => left.as_f32() == right.as_f32(),
        (
            mir::ScalarType::Float(FloatType::Float64),
            mir::ScalarValue::Float(left),
            mir::ScalarValue::Float(right),
        ) => left.as_f64() == right.as_f64(),
        (_, left, right) => left == right,
    }
}

fn order_collection_entries(
    definition: &mir::CollectionType,
    entries: &mut CollectionEntries,
) -> Result<(), InterpreterError> {
    let Some(comparator) = definition.comparator else {
        return Ok(());
    };
    let keyed = definition.kind == mir::CollectionKind::SortedDictionary;
    if entries.iter().any(|(key, value)| {
        let candidate = if keyed { key.as_ref() } else { Some(value) };
        candidate.is_none_or(|candidate| {
            compare_collection_values(comparator, candidate, candidate).is_none()
        })
    }) {
        return Err(InterpreterError::new(
            "ordered collection entry does not match its comparator identity",
        ));
    }
    entries.sort_by(|(left_key, left_value), (right_key, right_value)| {
        let left = if keyed {
            left_key.as_ref().expect("validated sorted dictionary key")
        } else {
            left_value
        };
        let right = if keyed {
            right_key.as_ref().expect("validated sorted dictionary key")
        } else {
            right_value
        };
        compare_collection_values(comparator, left, right)
            .expect("validated ordered collection value")
    });
    Ok(())
}

fn compare_collection_values(
    comparator: mir::CollectionComparator,
    left: &LocalValue,
    right: &LocalValue,
) -> Option<Ordering> {
    match (comparator, left, right) {
        (
            mir::CollectionComparator::SignedInteger(_)
            | mir::CollectionComparator::UnsignedInteger(_),
            LocalValue::Scalar(mir::ScalarValue::Integer(left)),
            LocalValue::Scalar(mir::ScalarValue::Integer(right)),
        ) if left.ty == right.ty => Some(left.compare(*right)),
        (
            mir::CollectionComparator::Bool,
            LocalValue::Scalar(mir::ScalarValue::Bool(left)),
            LocalValue::Scalar(mir::ScalarValue::Bool(right)),
        ) => Some(left.cmp(right)),
        (
            mir::CollectionComparator::StringBytes,
            LocalValue::String(left),
            LocalValue::String(right),
        ) => Some(left.as_bytes().cmp(right.as_bytes())),
        _ => None,
    }
}

fn repeat_collection_entries(
    value: LocalValue,
    count: usize,
) -> Result<CollectionEntries, &'static str> {
    if count.checked_mul(core::mem::size_of::<u64>()).is_none() {
        return Err("P1313");
    }
    let mut entries = Vec::new();
    entries.try_reserve_exact(count).map_err(|_| "P1313")?;
    entries.extend(core::iter::repeat_n((None, value), count));
    Ok(entries)
}

fn display_scalar(value: mir::ScalarValue) -> Result<String, InterpreterError> {
    Ok(match value {
        mir::ScalarValue::Integer(value) => value.display(),
        mir::ScalarValue::Bool(value) => value.to_string(),
        mir::ScalarValue::Float(value) => value.display(),
        mir::ScalarValue::Enum(_) => "<enum>".to_string(),
        mir::ScalarValue::Inline(_) => {
            return Err(InterpreterError::new(
                "MIR inline value has no display conversion",
            ));
        }
    })
}

fn render_format(
    format: &mir::FormatExpression,
    values: &[EvaluationValue],
) -> Result<String, InterpreterError> {
    use crate::format_string::{FormatConversion, FormatPiece};

    let mut output = String::new();
    for piece in &format.pieces {
        match piece {
            FormatPiece::Literal(value) => output.push_str(value),
            FormatPiece::Argument { index, spec } => {
                let value = values.get(*index as usize).ok_or_else(|| {
                    InterpreterError::new("MIR format argument index is out of bounds")
                })?;
                let rendered = match (spec.conversion, value) {
                    (FormatConversion::Display, EvaluationValue::Scalar(value)) => {
                        display_scalar(*value)?
                    }
                    (FormatConversion::Display, EvaluationValue::String(value)) => {
                        value.to_string()
                    }
                    (
                        FormatConversion::Decimal,
                        EvaluationValue::Scalar(mir::ScalarValue::Integer(value)),
                    ) => {
                        if value.ty.is_signed() {
                            value.signed_value().to_string()
                        } else {
                            value.unsigned_value().to_string()
                        }
                    }
                    (
                        FormatConversion::HexLower
                        | FormatConversion::HexUpper
                        | FormatConversion::Octal
                        | FormatConversion::Binary,
                        EvaluationValue::Scalar(mir::ScalarValue::Integer(value)),
                    ) => format_integer_base(*value, spec.conversion),
                    (
                        FormatConversion::Float,
                        EvaluationValue::Scalar(mir::ScalarValue::Float(value)),
                    ) => format_fixed_float(*value, spec.precision.unwrap_or(6)),
                    _ => {
                        return Err(InterpreterError::new(
                            "MIR format conversion and argument type disagree",
                        ));
                    }
                };
                output.push_str(&apply_width(rendered, *spec));
            }
        }
    }
    Ok(output)
}

fn format_integer_base(
    value: IntegerValue,
    conversion: crate::format_string::FormatConversion,
) -> String {
    use crate::format_string::FormatConversion;
    let bits = value.unsigned_value();
    match conversion {
        FormatConversion::HexLower => format!("{bits:x}"),
        FormatConversion::HexUpper => format!("{bits:X}"),
        FormatConversion::Octal => format!("{bits:o}"),
        FormatConversion::Binary => format!("{bits:b}"),
        _ => unreachable!("only integer-base conversions reach this helper"),
    }
}

/// A finite binary64 value is a multiple of 2^-1074, so its decimal expansion
/// ends within this many fraction digits. Every later digit is zero. The
/// native runtime applies the same split (`format_fixed_float` in `doria-rt`).
const FIXED_FLOAT_EXACT_FRACTION_DIGITS: usize = 1074;

/// `%f` rounds the exact value to the requested fraction digits, ties to even
/// (Decision 0074).
fn format_fixed_float(value: FloatValue, precision: u32) -> String {
    let (value, negative) = match value.ty {
        crate::numeric::FloatType::Float32 => {
            let value = value.as_f32();
            (f64::from(value), value.is_sign_negative())
        }
        crate::numeric::FloatType::Float64 => {
            let value = value.as_f64();
            (value, value.is_sign_negative())
        }
    };
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if negative { "-Infinity" } else { "Infinity" }.to_string();
    }
    let precision = precision as usize;
    let exact = precision.min(FIXED_FLOAT_EXACT_FRACTION_DIGITS);
    let magnitude = value.abs();
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    text.push_str(&format!("{magnitude:.exact$}"));
    text.extend(core::iter::repeat_n('0', precision - exact));
    text
}

fn apply_width(mut value: String, spec: crate::format_string::FormatSpec) -> String {
    let width = spec.width.unwrap_or(0) as usize;
    if value.len() >= width {
        return value;
    }
    let padding = width - value.len();
    if spec.left_align {
        value.extend(core::iter::repeat_n(' ', padding));
        return value;
    }
    let fill = if spec.zero_pad { '0' } else { ' ' };
    if fill == '0' && value.starts_with('-') {
        let tail = value.split_off(1);
        let mut padded = String::with_capacity(width);
        padded.push('-');
        padded.extend(core::iter::repeat_n('0', padding));
        padded.push_str(&tail);
        padded
    } else {
        let mut padded = String::with_capacity(width);
        padded.extend(core::iter::repeat_n(fill, padding));
        padded.push_str(&value);
        padded
    }
}

fn read_local(
    locals: &[Option<LocalValue>],
    id: mir::LocalId,
) -> Result<&LocalValue, InterpreterError> {
    locals
        .get(id.0)
        .ok_or_else(|| InterpreterError::new(format!("MIR local local{} does not exist", id.0)))?
        .as_ref()
        .ok_or_else(|| {
            InterpreterError::new(format!(
                "MIR local local{} was read before assignment",
                id.0
            ))
        })
}

fn assign_local(
    program: &mir::Program,
    definitions: &[mir::Local],
    locals: &mut [Option<LocalValue>],
    id: mir::LocalId,
    value: LocalValue,
) -> Result<Option<LocalValue>, InterpreterError> {
    let definition = definitions
        .get(id.0)
        .filter(|local| local.id == id)
        .ok_or_else(|| InterpreterError::new(format!("MIR local local{} does not exist", id.0)))?;
    let compatible = matches!(
        (definition.ty, &value),
        (mir::Type::Scalar(expected), LocalValue::Scalar(actual)) if expected == actual.ty()
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::String, LocalValue::String(_))
            | (mir::Type::NullableString, LocalValue::NullableString(_))
            | (mir::Type::Mixed, LocalValue::Mixed(_))
            | (mir::Type::NullableMixed, LocalValue::NullableMixed(_))
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableScalar(expected), LocalValue::NullableScalar { ty, .. }) if expected == *ty
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::Class(expected), LocalValue::Class { class, .. })
            if class_is_subtype(program, *class, expected)
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableClass(expected), LocalValue::NullableClass { class, .. })
            if class_is_subtype(program, *class, expected)
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::SharedReference(expected), LocalValue::SharedReference { class, .. }) if expected == *class
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::WeakReference(expected), LocalValue::WeakReference { class, .. }) if expected == *class
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableSharedReference(expected), LocalValue::NullableSharedReference { class, .. }) if expected == *class
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableWeakReference(expected), LocalValue::NullableWeakReference { class, .. }) if expected == *class
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::WritableSharedReference(expected), LocalValue::WritableSharedReference { payload, .. }) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::WritableWeakReference(expected), LocalValue::WritableWeakReference { payload, .. }) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableWritableSharedReference(expected), LocalValue::NullableWritableSharedReference { payload, .. }) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableWritableWeakReference(expected), LocalValue::NullableWritableWeakReference { payload, .. }) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (
            mir::Type::ReadonlySharedReferenceAccess(expected),
            LocalValue::SharedReferenceAccess {
                payload,
                writable: false,
                ..
            }
        ) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::Function(expected), LocalValue::Function(actual))
            if expected == actual.function_type
    ) || matches!(
        (definition.ty, &value),
        (
            mir::Type::NullableFunction(expected),
            LocalValue::NullableFunction { function_type: actual, .. }
        ) if expected == *actual
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::ClosureEnvironment(expected), LocalValue::ClosureEnvironment(actual))
            if expected == actual.as_ref().map(|environment| environment.layout)
    ) || matches!(
        (definition.ty, &value),
        (
            mir::Type::NullableReadonlySharedReferenceAccess(expected),
            LocalValue::NullableSharedReferenceAccess {
                payload,
                writable: false,
                ..
            }
        ) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (
            mir::Type::NullableWritableSharedReferenceAccess(expected),
            LocalValue::NullableSharedReferenceAccess {
                payload,
                writable: true,
                ..
            }
        ) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (
            mir::Type::WritableSharedReferenceAccess(expected),
            LocalValue::SharedReferenceAccess {
                payload,
                writable: true,
                ..
            }
        ) if expected == *payload
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::Collection(expected), LocalValue::Collection(collection)) if expected == collection.ty
    ) || matches!(
        (definition.ty, &value),
        (ty @ (mir::Type::Region(_) | mir::Type::NullableRegion(_)), LocalValue::ByteRegion(region)) if ty == region.ty()
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableCollection(expected), LocalValue::Collection(collection))
            if expected == collection.ty && collection.nullable
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::PayloadEnum(expected), LocalValue::PayloadEnum(value))
            if expected == value.ty
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullablePayloadEnum(expected), LocalValue::NullablePayloadEnum { ty, .. })
            if expected == *ty
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::ForeignAggregate(expected), LocalValue::ForeignAggregate(value))
            if expected == value.ty
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableForeignAggregate(expected), LocalValue::NullableForeignAggregate { ty, .. })
            if expected == *ty
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::Interface(expected), LocalValue::Error(value)) if program.interface_vtables[value.vtable.0].interface == expected
    ) || matches!(
        (definition.ty, &value),
        (mir::Type::NullableInterface(expected), LocalValue::NullableError { interface, .. }) if expected == *interface
    );
    if !compatible {
        let actual = match &value {
            LocalValue::ByteRegion(_) => "byte region",
            LocalValue::Scalar(value) => match value.ty() {
                mir::ScalarType::Integer(value) => value.source_name(),
                mir::ScalarType::Float(value) => value.source_name(),
                mir::ScalarType::Bool => "bool",
                mir::ScalarType::Enum(_) => "enum",
                mir::ScalarType::Inline(ty) => ty.name(),
            },
            LocalValue::String(_) => "string",
            LocalValue::Mixed(_) => "mixed",
            LocalValue::NullableScalar { .. } => "nullable scalar",
            LocalValue::NullableString(_) => "?string",
            LocalValue::NullableMixed(_) => "?mixed",
            LocalValue::Error(_) => "Error",
            LocalValue::NullableError { .. } => "?Error",
            LocalValue::Class { .. } => "class",
            LocalValue::NullableClass { .. } => "nullable class",
            LocalValue::SharedReference { .. } => "shared reference",
            LocalValue::WeakReference { .. } => "weak reference",
            LocalValue::NullableSharedReference { .. } => "nullable shared reference",
            LocalValue::NullableWeakReference { .. } => "nullable weak reference",
            LocalValue::WritableSharedReference { .. } => "writable shared reference",
            LocalValue::WritableWeakReference { .. } => "writable weak reference",
            LocalValue::NullableWritableSharedReference { .. } => {
                "nullable writable shared reference"
            }
            LocalValue::NullableWritableWeakReference { .. } => "nullable writable weak reference",
            LocalValue::SharedReferenceAccess {
                writable: false, ..
            } => "readonly shared access",
            LocalValue::SharedReferenceAccess { writable: true, .. } => "writable shared access",
            LocalValue::NullableSharedReferenceAccess {
                writable: false, ..
            } => "nullable readonly shared access",
            LocalValue::NullableSharedReferenceAccess { writable: true, .. } => {
                "nullable writable shared access"
            }
            LocalValue::Collection(_) => "collection",
            LocalValue::PayloadEnum(_) => "payload enum",
            LocalValue::NullablePayloadEnum { .. } => "nullable payload enum",
            LocalValue::ForeignAggregate(_) => "foreign aggregate",
            LocalValue::NullableForeignAggregate { .. } => "nullable foreign aggregate",
            LocalValue::Function(_) => "function",
            LocalValue::NullableFunction { .. } => "nullable function",
            LocalValue::ClosureEnvironment(_) => "closure environment",
        };
        return Err(InterpreterError::new(format!(
            "MIR local local{} has type {}, but assignment produced {actual}",
            id.0, definition.ty
        )));
    }
    let slot = locals
        .get_mut(id.0)
        .ok_or_else(|| InterpreterError::new(format!("MIR local local{} does not exist", id.0)))?;
    Ok(slot.replace(value))
}

fn mixed_value_from_local(value: &LocalValue) -> Option<&MixedValue> {
    match value {
        LocalValue::Mixed(value) => Some(value),
        LocalValue::NullableMixed(Some(value)) => Some(value),
        LocalValue::NullableMixed(None) => None,
        _ => None,
    }
}

fn enum_case_in(
    program: &mir::Program,
    value: crate::enums::EnumValue,
) -> Result<&mir::EnumCaseDefinition, InterpreterError> {
    program
        .enums
        .get(value.enum_id.0)
        .filter(|definition| definition.id == value.enum_id)
        .and_then(|definition| definition.cases.get(value.case_id.index))
        .filter(|case| case.id == value.case_id)
        .ok_or_else(|| InterpreterError::new("MIR enum case does not exist"))
}

fn enum_backing_in(
    program: &mir::Program,
    enum_id: crate::enums::EnumId,
    value: crate::enums::EnumValue,
) -> Result<crate::enums::EnumBackingValue, InterpreterError> {
    if value.enum_id != enum_id {
        return Err(InterpreterError::new(
            "MIR enum backing projection changed enum identity",
        ));
    }
    enum_case_in(program, value)?
        .backing_value
        .clone()
        .ok_or_else(|| InterpreterError::new("MIR enum backing projection has no backing value"))
}

fn function_in(
    program: &mir::Program,
    id: mir::FunctionId,
) -> Result<&mir::Function, InterpreterError> {
    program
        .functions
        .get(id.0)
        .filter(|function| function.id == id)
        .ok_or_else(|| {
            InterpreterError::new(format!("MIR FunctionId function{} does not exist", id.0))
        })
}

fn class_in(
    program: &mir::Program,
    id: crate::class_layout::ClassId,
) -> Result<&mir::Class, InterpreterError> {
    program
        .classes
        .get(id.0)
        .filter(|class| class.id == id)
        .ok_or_else(|| InterpreterError::new(format!("MIR ClassId class{} does not exist", id.0)))
}

fn class_is_subtype(
    program: &mir::Program,
    value: crate::class_layout::ClassId,
    target: crate::class_layout::ClassId,
) -> bool {
    value == target
        || program
            .classes
            .get(value.0)
            .filter(|class| class.id == value)
            .is_some_and(|class| class.ancestors.contains(&target))
}

fn local_in(function: &mir::Function, id: mir::LocalId) -> Result<&mir::Local, InterpreterError> {
    function
        .locals
        .get(id.0)
        .filter(|local| local.id == id)
        .ok_or_else(|| InterpreterError::new(format!("MIR LocalId local{} does not exist", id.0)))
}

fn temporary_argument_drop_order(
    args: &[mir::Rvalue],
    callee: &mir::Function,
    parameter_offset: usize,
    promoted: impl Fn(usize) -> bool,
) -> Result<Vec<usize>, InterpreterError> {
    let mut drops = Vec::new();
    for (index, argument) in args.iter().enumerate() {
        let temporary = argument.owned_temporary_class().is_some()
            || argument.owned_temporary_collection().is_some()
            || argument.owned_temporary_shared().is_some()
            || argument.owned_temporary_payload_enum().is_some()
            || argument.mixed_ownership() == mir::MixedOwnership::Owned;
        if !temporary || promoted(index) {
            continue;
        }
        let parameter = *callee.params.get(index + parameter_offset).ok_or_else(|| {
            InterpreterError::new(format!(
                "MIR function{} is missing parameter {}",
                callee.id.0,
                index + parameter_offset
            ))
        })?;
        if !local_in(callee, parameter)?.owned {
            drops.push(index);
        }
    }
    if drops
        .iter()
        .all(|index| args[*index].transferred_owned_local().is_some())
    {
        drops.sort_by_key(|index| {
            args[*index]
                .transferred_owned_local()
                .expect("all reordered owned temporaries have source-order locals")
                .0
        });
    }
    Ok(drops)
}

fn block_in(
    function: &mir::Function,
    id: mir::BlockId,
) -> Result<&mir::BasicBlock, InterpreterError> {
    function
        .blocks
        .get(id.0)
        .filter(|block| block.id == id)
        .ok_or_else(|| InterpreterError::new(format!("MIR BlockId block{} does not exist", id.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_wide_inline_places_do_not_use_interface_payload_rules() {
        let program =
            crate::lower_source_to_mir("wide-inline-home.doria", "function main(): void {}")
                .unwrap();
        let interpreter = Interpreter::new(
            &program,
            InterpreterLimits::default(),
            MirIo::default(),
            || Ok(0),
            host::Streams::Captured,
        )
        .unwrap();
        let class = crate::class_layout::ClassId(0);
        for ty in [
            crate::inline_value::InlineValueType::Deadline,
            crate::inline_value::InlineValueType::RegistrationKey(class),
            crate::inline_value::InlineValueType::ReadTransferKey(class),
            crate::inline_value::InlineValueType::WriteTransferKey(class),
            crate::inline_value::InlineValueType::WatchKey(class),
        ] {
            for bits in [0, (1_u128 << 96) | 27, u128::MAX] {
                let scalar = mir::ScalarType::Inline(ty);
                let value = mir::ScalarValue::Inline(crate::inline_value::InlineValue { ty, bits });
                let source = LocalValue::Scalar(value);
                let widened = interpreter
                    .project_place_value(source.clone(), mir::Type::NullableScalar(scalar))
                    .unwrap();
                assert_eq!(
                    widened,
                    LocalValue::NullableScalar {
                        ty: scalar,
                        value: Some(value)
                    }
                );
                assert_eq!(
                    interpreter
                        .project_place_value(widened, mir::Type::Scalar(scalar))
                        .unwrap(),
                    source
                );
                if ty.nominal_class().is_some() {
                    assert!(inline_value::nominal_parts(&source).is_err());
                }
            }
        }
    }

    #[test]
    fn borrowed_collection_places_reuse_live_sources_and_reclaim_expired_sources() {
        for (setup, iteration) in [
            (
                "Item[] $items = [new Item()];",
                "let $view = first($items);",
            ),
            (
                "",
                "Item[] $items = [new Item()]; let $view = first($items);",
            ),
        ] {
            let source = format!(
                r#"
class Item {{ int $value = 42; }}
function first(Item[] $items): Item {{ return $items[0]; }}
function main(): void {{
    {setup}
    let writable $count = 0;
    while ($count < 1000) {{
        {iteration}
        $count++;
    }}
}}
"#
            );
            let metrics = closure_metrics(&source);
            assert_eq!(metrics.borrowed_collection_sources, 1, "{source}");
        }
    }

    #[test]
    fn borrowed_payload_places_reuse_layout_paths_across_owner_lifetimes() {
        let metrics = closure_metrics(
            r#"
class Item { int $value = 42; }
enum Packet { case Value(Item $item); }
enum Envelope { case Wrapped(Packet $packet); }
function item(Packet $packet): Item {
    return match ($packet) { Packet::Value($item) => $item, };
}
function nested(Envelope $envelope): Item {
    return match ($envelope) { Envelope::Wrapped($packet) => item($packet), };
}
function main(): void {
    let writable $count = 0;
    while ($count < 1000) {
        let $owner = Envelope::Wrapped(Packet::Value(new Item()));
        if (nested($owner)->value != 42) { panic("payload"); }
        $count++;
    }
}
"#,
        );
        assert_eq!(metrics.payload_projection_paths, 2);
    }

    fn closure_metrics(source: &str) -> InterpreterMetrics {
        let program = crate::lower_source_to_mir("closure-allocation.doria", source)
            .expect("allocation fixture should lower");
        let (output, metrics) =
            interpret_internal_observed(&program, InterpreterLimits::default(), MirIo::default())
                .expect("allocation fixture should execute");
        assert_eq!(output.output.exit_status, 0);
        metrics
    }

    #[test]
    fn no_capture_closures_allocate_no_environment() {
        let metrics = closure_metrics(
            r#"
function main(): void
{
    let $answer = fn() => 42;
    let writable $i = 0;
    while ($i < 100) {
        $answer();
        $i++;
    }
}
"#,
        );

        assert_eq!(metrics.closure_environment_allocations, 0);
        assert_eq!(metrics.live_closure_environments, 0);
    }

    #[test]
    fn repeatable_invocation_and_moves_do_not_allocate_environments() {
        let metrics = closure_metrics(
            r#"
function main(): void
{
    let $base = 42;
    let $created = fn() with (take $base) => $base;
    let $moved = $created;
    let writable $i = 0;
    while ($i < 100) {
        $moved();
        $i++;
    }
}
"#,
        );

        assert_eq!(metrics.closure_environment_allocations, 1);
        assert_eq!(metrics.live_closure_environments, 0);
    }

    #[test]
    fn repeated_strings_share_one_immutable_allocation() {
        let string = SharedString::from("shared");
        let entries =
            repeat_collection_entries(LocalValue::String(string.clone()), 3).expect("small fill");

        assert_eq!(Rc::strong_count(&string), 4);
        for (_, value) in entries {
            let LocalValue::String(value) = value else {
                panic!("string fill produced another value type");
            };
            assert!(Rc::ptr_eq(&string, &value));
        }
    }

    #[test]
    fn oversized_repeat_capacity_uses_the_catalogued_panic_identity() {
        let count = usize::MAX / core::mem::size_of::<u64>() + 1;
        let error =
            repeat_collection_entries(LocalValue::Scalar(mir::ScalarValue::Bool(false)), count)
                .expect_err("native-word capacity overflow should be rejected");

        assert_eq!(error, "P1313");
    }
}
