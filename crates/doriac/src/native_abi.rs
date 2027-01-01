//! Shared helpers for the implementation-private native function ABI.

pub mod c_abi;

use crate::mir;

pub(crate) fn call_return_type(
    function: &mir::Function,
    virtual_dispatch: bool,
) -> mir::ReturnType {
    if virtual_dispatch {
        function
            .method
            .as_ref()
            .and_then(|method| method.virtual_family.as_ref())
            .expect("validated virtual call has a canonical family")
            .return_type
    } else {
        function.return_type
    }
}

pub(crate) fn call_result_uses_same_carrier(
    physical: mir::ReturnType,
    logical: mir::ReturnType,
) -> bool {
    if physical == logical {
        return true;
    }
    let (mir::ReturnType::Value(source), mir::ReturnType::Value(target)) = (physical, logical)
    else {
        return false;
    };
    nullable_payload_type(source) == Some(target)
        && matches!(
            source,
            mir::Type::NullableClass(_)
                | mir::Type::NullableInterface(_)
                | mir::Type::NullableCollection(_)
                | mir::Type::NullableMixed
                | mir::Type::NullableFunction(_)
                | mir::Type::NullableSharedReference(_)
                | mir::Type::NullableWeakReference(_)
                | mir::Type::NullableWritableSharedReference(_)
                | mir::Type::NullableWritableWeakReference(_)
                | mir::Type::NullableReadonlySharedReferenceAccess(_)
                | mir::Type::NullableWritableSharedReferenceAccess(_)
        )
}

/// Multi-word collection values use the shared aggregate slot ABI in both
/// native backends, including inline descriptors that do not own their bytes.
pub fn collection_uses_aggregate_storage(program: &mir::Program, ty: mir::Type) -> bool {
    ty.shared_interface().is_some()
        || matches!(ty, mir::Type::Scalar(mir::ScalarType::Inline(ty)) if ty.storage_bytes() > 8)
        || matches!(ty, mir::Type::NullableScalar(mir::ScalarType::Inline(_)))
        || matches!(
            ty,
            mir::Type::Interface(_)
                | mir::Type::NullableInterface(_)
                | mir::Type::Function(_)
                | mir::Type::NullableFunction(_)
                | mir::Type::Region(_)
                | mir::Type::NullableRegion(_)
        )
        || match ty {
            mir::Type::Class(class) | mir::Type::NullableClass(class) => program
                .classes
                .get(class.0)
                .is_some_and(|class| class.is_open),
            _ => false,
        }
}

pub const ASSERTION_ERROR_DESCRIPTOR_MAGIC: u64 = 0xA557_0004;
pub const IO_ERROR_PROGRESS_DESCRIPTOR_MAGIC: u64 = 0x10E0_0005;
pub const INTERFACE_VTABLE_HEADER_WORDS: usize = 12;
pub const INTERFACE_VTABLE_CLASS_DESCRIPTOR_WORD: u32 = 8;
pub const INTERFACE_VTABLE_INTERFACE_WORD: u32 = 9;
pub const INTERFACE_VTABLE_IO_TRANSFERRED_COUNT_WORD: u32 = 10;
pub const INTERFACE_VTABLE_IO_PROGRESS_MAGIC_WORD: u32 = 11;
pub const CLASS_DESCRIPTOR_INTERFACE_WORD: u32 = 5;

/// Target C layout for the runtime's three independent I/O status records and
/// four byte-sized control flags. Both emitters use the same scratch contract.
pub(crate) fn transfer_control_size(pointer_bytes: u32) -> u32 {
    let status = (16 + pointer_bytes + 3).next_multiple_of(8);
    (3 * status + 4).next_multiple_of(8)
}

/// The kind byte every runtime entry point that takes or returns a
/// transfer-group key uses (Decision 0140). A key type names its own kind
/// through `InlineValueType::transfer_entry_kind`.
pub const TRANSFER_KIND_WRITE: u8 = 0;
pub const TRANSFER_KIND_READ: u8 = 1;
pub const TRANSFER_KIND_WATCH: u8 = 2;

/// The `Doria\Std\Io\TransferCompletion` case, by declaration index, that a
/// completed operation of each runtime kind fills: `Read`, `Write`, `Ready`.
pub(crate) const TRANSFER_COMPLETION_CASES: [(u8, usize); 3] = [
    (TRANSFER_KIND_READ, 0),
    (TRANSFER_KIND_WRITE, 1),
    (TRANSFER_KIND_WATCH, 2),
];

pub const PROCESS_EXIT: &str = "dr_v1_exit_process";
pub const STRING_RETAIN: &str = "dr_v1_string_retain";
pub const STRING_RELEASE: &str = "dr_v1_string_release";
pub const STRING_CONCAT: &str = "dr_v1_string_concat";
pub const STRING_COMPARE: &str = "dr_v1_string_compare";
pub const STRING_DATA: &str = "dr_v1_string_data";
pub const STRING_LENGTH: &str = "dr_v1_string_length";
pub const STRING_BYTE_LENGTH: &str = "dr_v1_string_byte_length";
pub const STRING_HASH: &str = "dr_v1_string_hash";
pub const STRING_GRAPHEME_LENGTH: &str = "dr_v1_string_grapheme_length";
pub const STRING_DISPLAY_WIDTH: &str = "dr_v1_string_display_width";
pub const STRING_GRAPHEME_BOUNDARY_AFTER: &str = "dr_v1_string_grapheme_boundary_after";
pub const STRING_TEXT_BETWEEN: &str = "dr_v2_string_text_between";
pub const STRING_IS_EMPTY: &str = "dr_v1_string_is_empty";
pub const STRING_TO_BYTES: &str = "dr_v1_string_to_bytes";
pub const STRING_TRIM: &str = "dr_v2_string_trim";
pub const STRING_TRIM_START: &str = "dr_v2_string_trim_start";
pub const STRING_TRIM_END: &str = "dr_v2_string_trim_end";
pub const STRING_LOWER: &str = "dr_v2_string_lower";
pub const STRING_UPPER: &str = "dr_v2_string_upper";
pub const STRING_LOWER_FIRST: &str = "dr_v2_string_lower_first";
pub const STRING_UPPER_FIRST: &str = "dr_v2_string_upper_first";
pub const STRING_CONTAINS: &str = "dr_v1_string_contains";
pub const STRING_STARTS_WITH: &str = "dr_v1_string_starts_with";
pub const STRING_ENDS_WITH: &str = "dr_v1_string_ends_with";
pub const STRING_CONTAINS_IGNORE_CASE: &str = "dr_v2_string_contains_ignore_case";
pub const STRING_STARTS_WITH_IGNORE_CASE: &str = "dr_v2_string_starts_with_ignore_case";
pub const STRING_ENDS_WITH_IGNORE_CASE: &str = "dr_v2_string_ends_with_ignore_case";
pub const STRING_EQUALS_IGNORE_CASE: &str = "dr_v2_string_equals_ignore_case";
pub const STRING_INDEX_OF: &str = "dr_v1_string_index_of";
pub const STRING_LAST_INDEX_OF: &str = "dr_v1_string_last_index_of";
pub const STRING_INDEX_OF_IGNORE_CASE: &str = "dr_v2_string_index_of_ignore_case";
pub const STRING_LAST_INDEX_OF_IGNORE_CASE: &str = "dr_v2_string_last_index_of_ignore_case";
pub const STRING_COUNT_OCCURRENCES: &str = "dr_v2_string_count_occurrences";
pub const STRING_REPLACE: &str = "dr_v2_string_replace";
pub const STRING_SPLIT: &str = "dr_v2_string_split";
pub const STRING_JOIN: &str = "dr_v2_string_join";
pub const STRING_SLICE: &str = "dr_v2_string_slice";
pub const STRING_REPEAT: &str = "dr_v2_string_repeat";
pub const STRING_PAD_START: &str = "dr_v2_string_pad_start";
pub const STRING_PAD_END: &str = "dr_v2_string_pad_end";
pub const STRING_FROM_BYTES: &str = "dr_v1_string_from_bytes";
pub const STRING_FROM_BYTES_AT: &str = "dr_v2_string_from_bytes_at";
pub const BYTES_LINE_END: &str = "dr_v2_bytes_line_end";
pub const STRING_WRITE_STDOUT: &str = "dr_v2_write_string_stdout";
pub const STRING_WRITE_STDERR: &str = "dr_v2_write_string_stderr";
pub const READ_STDIN_LINE: &str = "dr_v2_read_stdin_line";
/// Writes a prompt, flushes stdout, then reads one line. The single runtime
/// operation behind `read_line(string $prompt = ""): ?string`.
pub const READ_STDIN_LINE_PROMPTED: &str = "dr_v2_read_stdin_line_prompted";
pub const INT_PARSE: &str = "dr_v1_int_parse";
pub const FLOAT_PARSE: &str = "dr_v1_float_parse";
pub const NULLABLE_STRING_EQUAL: &str = "dr_v1_nullable_string_equal";
pub const FORMAT_STRING: &str = "dr_v1_format_string";
pub const FORMAT_I64: &str = "dr_v1_format_i64";
pub const FORMAT_U64: &str = "dr_v1_format_u64";
pub const FORMAT_F32: &str = "dr_v1_format_f32";
pub const FORMAT_F64: &str = "dr_v1_format_f64";
pub const BYTES_COPY: &str = "dr_v1_bytes_copy";
pub const BYTES_ALLOCATE: &str = "dr_v2_bytes_allocate";
pub const BYTES_FREE: &str = "dr_v1_bytes_free";
/// Releases a `CString` or `Utf16String` buffer (Decision 0148 section 9).
pub const FOREIGN_STRING_FREE: &str = "dr_v1_foreign_string_free";
/// The box behind an open class value's handle (Decision 0148 section 11):
/// the object word, then the descriptor word.
pub const HANDLE_BOX_CREATE: &str = "dr_v1_handle_box_create";
pub const HANDLE_BOX_FREE: &str = "dr_v1_handle_box_free";

/// The runtime function that builds an owned foreign string from a string:
/// `(frame, string) -> buffer`, null from a `tryFrom` form for text with NUL.
pub const fn foreign_string_constructor(
    encoding: crate::foreign::ForeignStringEncoding,
    fallible: bool,
) -> &'static str {
    match (encoding, fallible) {
        (crate::foreign::ForeignStringEncoding::Utf8, false) => "dr_v2_c_string_from",
        (crate::foreign::ForeignStringEncoding::Utf8, true) => "dr_v2_c_string_try_from",
        (crate::foreign::ForeignStringEncoding::Utf16, false) => "dr_v2_utf16_string_from",
        (crate::foreign::ForeignStringEncoding::Utf16, true) => "dr_v2_utf16_string_try_from",
    }
}

/// The runtime function behind `String::fromCString` or
/// `String::fromUtf16`: `(frame, pointer) -> ?string`.
pub const fn foreign_string_reader(
    encoding: crate::foreign::ForeignStringEncoding,
) -> &'static str {
    match encoding {
        crate::foreign::ForeignStringEncoding::Utf8 => "dr_v2_string_from_c_string",
        crate::foreign::ForeignStringEncoding::Utf16 => "dr_v2_string_from_utf16",
    }
}
pub const BYTES_LENGTH: &str = "dr_v1_bytes_length";
pub const BYTES_DATA: &str = "dr_v1_bytes_data";
pub const BYTES_GET: &str = "dr_v2_bytes_get";
pub const BYTES_SET: &str = "dr_v2_bytes_set";
pub const BYTES_REGION: &str = "dr_v2_bytes_region";
pub const BYTE_REGION_SUBREGION: &str = "dr_v2_byte_region_subregion";
pub const BYTE_REGION_GET: &str = "dr_v2_byte_region_get";
pub const BYTE_REGION_SET: &str = "dr_v2_byte_region_set";
pub const BYTE_REGION_COPY: &str = "dr_v1_byte_region_copy";
pub const BYTE_REGION_COPY_WITHIN: &str = "dr_v1_byte_region_copy_within";
/// Typed array regions (Decision 0148 section 8): readonly and writable
/// formation from a `T[]`, subregions, the array header over a region's
/// elements that the element operations of `T[]` take, and `copyFrom` of
/// elements that are plain bytes.
pub const ARRAY_REGION: &str = "dr_v2_array_region";
pub const WRITABLE_ARRAY_REGION: &str = "dr_v1_writable_array_region";
pub const ARRAY_REGION_SUBREGION: &str = "dr_v2_array_region_subregion";
pub const ARRAY_REGION_VIEW: &str = "dr_v1_array_region_view";
pub const ARRAY_REGION_COPY: &str = "dr_v1_array_region_copy";
/// Decision 0148 section 16: stores the system code a foreign call left,
/// and reads the stored code.
pub const CAPTURE_SYSTEM_CODE: &str = "dr_v1_capture_system_code";
pub const LAST_SYSTEM_CODE: &str = "dr_v1_last_system_code";
/// Decision 0148 section 13: the runtime's record of the Doria frame of the
/// outbound foreign call in progress, which generated code stores before
/// and after every foreign call; the entry of a C-callable function, which checks
/// the thread and links the function's frame to that record; and the
/// recording of the thread running Doria code at process entry.
/// The active span of a frame of `function`, relative to the function's own
/// start, as the runtime's two 32-bit fields in one little-endian word.
pub(crate) fn active_span_word(function: &crate::mir::Function, span: crate::source::Span) -> u64 {
    let relative = |offset: usize| (offset as u32).wrapping_sub(function.source_span.start as u32);
    u64::from(relative(span.start)) | u64::from(relative(span.end)) << 32
}

pub const FOREIGN_CALL_FRAME: &str = "dr_v1_foreign_call_frame";

/// How generated code addresses a data symbol the runtime defines, such as
/// [`FOREIGN_CALL_FRAME`]. Every object decides it once from its target and
/// from how it links the runtime, and both native backends follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeDataAccess {
    /// The symbol itself. The runtime is linked into the same image (an
    /// executable links the runtime archive), or the dynamic linker binds
    /// data across images through position-independent references (ELF
    /// and Mach-O).
    Direct,
    /// The import slot `__imp_<symbol>` that holds the symbol's address. A
    /// Windows DLL that links the runtime DLL (the native companion) reaches
    /// runtime data only through it: the import library defines no data
    /// symbol of its own, and COFF has no automatic data import.
    ImportSlot,
}

impl RuntimeDataAccess {
    /// The access of an object for the target `triple`
    /// (`<architecture>-<vendor>-<system>[-<environment>]`), linking the
    /// shared runtime (a companion library) or the runtime archive.
    pub fn for_object(triple: &str, shared_runtime: bool) -> Self {
        let windows = triple.split('-').nth(2) == Some("windows");
        if windows && shared_runtime {
            Self::ImportSlot
        } else {
            Self::Direct
        }
    }

    /// The symbol generated code references for the runtime data `name`.
    /// For an import slot it holds the address of `name`.
    pub fn symbol(self, name: &str) -> String {
        match self {
            Self::Direct => name.to_string(),
            Self::ImportSlot => format!("__imp_{name}"),
        }
    }
}

/// How an object marks the symbols the shared library linked from it
/// exports: the native companion's region, callback and binding entries
/// (Decision 0148 section 23), which its host finds by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolExport {
    /// ELF and Mach-O shared libraries export every global symbol.
    Global,
    /// A COFF DLL exports only the symbols its objects mark for export
    /// (`__declspec(dllexport)`): `/EXPORT:` linker directives in the
    /// object's `.drectve` section, or `-export:` for a GNU environment.
    Directive { gnu: bool },
}

impl SymbolExport {
    /// The export marking of an object for the target `triple`
    /// (`<architecture>-<vendor>-<system>[-<environment>]`).
    pub fn for_object(triple: &str) -> Self {
        let mut parts = triple.split('-').skip(2);
        if parts.next() != Some("windows") {
            return Self::Global;
        }
        Self::Directive {
            gnu: parts
                .next()
                .is_some_and(|environment| environment.starts_with("gnu")),
        }
    }
}

pub const ENTER_C_FUNCTION: &str = "dr_v1_enter_c_function";
/// Enters a companion region entry: the thread check, then the host's
/// frame as the region's parent (Decision 0148 section 23).
pub const ENTER_REGION: &str = "dr_v1_enter_region";
/// Enters a companion binding entry: the thread check, then the host's
/// frame as the entry's own (Decision 0148 section 23).
pub const ENTER_BINDING: &str = "dr_v1_enter_binding";
/// The host a companion's callback entries forward to.
pub const REGION_HOST: &str = "dr_v1_region_host";
/// The slot accessors of content values (Decision 0148 section 23, entry
/// ABI version 1): `store(slot, value)` lends a value's content, and
/// `load` copies a slot's content into a value the companion owns.
pub const REGION_SLOT_STORE_TEXT: &str = "dr_v1_region_slot_store_text";
pub const REGION_SLOT_LOAD_TEXT: &str = "dr_v1_region_slot_load_text";
pub const REGION_SLOT_STORE_BYTES: &str = "dr_v1_region_slot_store_bytes";
pub const REGION_SLOT_LOAD_BYTES: &str = "dr_v1_region_slot_load_bytes";
pub const REGION_SLOT_STORE_ARRAY: &str = "dr_v1_region_slot_store_array";
pub const REGION_SLOT_LOAD_ARRAY: &str = "dr_v1_region_slot_load_array";
pub const REGION_SLOT_STORE_FOREIGN_STRING: &str = "dr_v1_region_slot_store_foreign_string";
pub const REGION_SLOT_LOAD_FOREIGN_STRING: &str = "dr_v1_region_slot_load_foreign_string";

/// How a `RegionSlot` statement moves a slot's value, shared by both
/// native backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionSlotForm {
    /// Copied between the local's storage and the slot in its native layout.
    Native,
    /// A string, through the text accessors; `nullable` for `?string`.
    Text { nullable: bool },
    /// A `Bytes` buffer.
    Bytes,
    /// A typed array of C-layout elements.
    Array(crate::mir::CollectionTypeId),
    /// A `CString` or `Utf16String` of `unit_bytes`-byte code units.
    ForeignString { unit_bytes: u64 },
    /// A region view `{data, length}`; `nullable` for a `?` region, whose
    /// local also holds its presence.
    Region { nullable: bool },
}

impl RegionSlotForm {
    pub fn of(slot: mir::CompanionSlot, ty: mir::Type, program: &mir::Program) -> Option<Self> {
        let collection = |ty: mir::Type| match ty {
            mir::Type::Collection(id) => program.collection_types.get(id.0).map(|c| (id, c.kind)),
            _ => None,
        };
        Some(match slot.value.kind {
            mir::UnsafeRegionValueKind::Native => Self::Native,
            mir::UnsafeRegionValueKind::Text => Self::Text {
                nullable: ty == mir::Type::NullableString,
            },
            mir::UnsafeRegionValueKind::Buffer => match collection(ty)? {
                (_, mir::CollectionKind::Bytes) => Self::Bytes,
                (id, mir::CollectionKind::TypedArray) => Self::Array(id),
                _ => return None,
            },
            mir::UnsafeRegionValueKind::ForeignString => match collection(ty)? {
                (_, mir::CollectionKind::ForeignString(encoding)) => Self::ForeignString {
                    unit_bytes: match encoding {
                        crate::foreign::ForeignStringEncoding::Utf8 => 1,
                        crate::foreign::ForeignStringEncoding::Utf16 => 2,
                    },
                },
                _ => return None,
            },
            mir::UnsafeRegionValueKind::Region => Self::Region {
                nullable: matches!(ty, mir::Type::NullableRegion(_)),
            },
            mir::UnsafeRegionValueKind::HostToken => return None,
        })
    }
}
pub const RECORD_DORIA_THREAD: &str = "dr_v1_record_doria_thread";
/// Decision 0148 section 14 (amendment of 2026-11-17): the trampoline
/// through which the fast profile calls a variadic C function, and the
/// byte offsets of the runtime's `DrVariadicCallV1` it reads and writes:
/// eight integer and eight float argument register images, the indirect
/// result register, the System V vector register count, the stack area's
/// size and address, and two integer and four float result registers.
pub const VARIADIC_CALL: &str = "dr_v1_variadic_call";
pub const VARIADIC_CALL_INTEGER: i32 = 0;
pub const VARIADIC_CALL_FLOAT: i32 = 64;
pub const VARIADIC_CALL_INDIRECT_RESULT: i32 = 128;
pub const VARIADIC_CALL_VECTOR_REGISTERS: i32 = 136;
pub const VARIADIC_CALL_STACK_BYTES: i32 = 144;
pub const VARIADIC_CALL_STACK: i32 = 152;
pub const VARIADIC_CALL_RETURN_INTEGER: i32 = 160;
pub const VARIADIC_CALL_RETURN_FLOAT: i32 = 176;
pub const VARIADIC_CALL_SIZE: u32 = 208;

/// The runtime's number for a system code source, which
/// `CAPTURE_SYSTEM_CODE` takes.
pub const fn system_code_source(source: crate::foreign::SystemCodeSource) -> u32 {
    match source {
        crate::foreign::SystemCodeSource::Errno => 0,
        crate::foreign::SystemCodeSource::WindowsLastError => 1,
    }
}
/// Decision 0110 child processes: one checked transport for every `Child`
/// intrinsic (operation tag, child payload, operand words, checked outputs).
pub const CHECKED_PROCESS: &str = "dr_v1_checked_process";
pub const TERMINAL_OPERATE: &str = "dr_v1_terminal_operate";
pub const TERMINAL_AWAIT_EVENT: &str = "dr_v1_terminal_await_event";
pub const BYTES_EQUAL: &str = "dr_v1_bytes_equal";
pub const BYTES_FROM_COLLECTION: &str = "dr_v1_bytes_from_collection";
pub const BYTES_TO_COLLECTION: &str = "dr_v1_bytes_to_collection";
pub const READ_FILE_BYTES: &str = "dr_v2_read_file_bytes";
pub const READ_STDIN_BYTES: &str = "dr_v2_read_stdin_bytes";
pub const CHECKED_IO: &str = "dr_v4_checked_io";
pub const CHECKED_STANDARD_STREAM_IO: &str = "dr_v1_checked_standard_stream_io";
pub const FILE_READINESS_SOURCE: &str = "dr_v1_file_object_readiness_source";
pub const FILE_READINESS_SOURCE_HOME: &str = "dr_v1_file_object_readiness_source_home";
pub const STANDARD_READINESS_SOURCE: &str = "dr_v1_standard_stream_readiness_source";
pub const STANDARD_READINESS_SOURCE_HOME: &str = "dr_v1_standard_stream_readiness_source_home";
pub const PENDING_REQUEST_CONFIGURE_FILE: &str = "dr_v1_checked_pending_request_configure_file";
pub const PENDING_REQUEST_CONFIGURE_STANDARD: &str =
    "dr_v1_checked_pending_request_configure_standard";
pub const PENDING_REQUEST_COMPLETE: &str = "dr_v1_pending_request_complete";
pub const CHECKED_PENDING_REQUEST_OUTCOME: &str = "dr_v1_checked_pending_request_outcome";
pub const DEADLINE_FROM_NOW: &str = "dr_v1_deadline_from_now";
pub const CANCELLATION_NEW: &str = "dr_v2_cancellation_new";
pub const CANCELLATION_RETAIN: &str = "dr_v2_cancellation_retain";
pub const CANCELLATION_RELEASE: &str = "dr_v1_cancellation_release";
pub const CANCELLATION_IS_REQUESTED: &str = "dr_v1_cancellation_is_requested";
pub const CHECKED_CANCELLATION_REQUEST: &str = "dr_v2_checked_cancellation_request";

pub const fn inline_copy_retain_symbol(
    ty: crate::inline_value::InlineValueType,
) -> Option<&'static str> {
    match ty.lifecycle() {
        crate::inline_value::InlineValueLifecycle::Trivial => None,
        crate::inline_value::InlineValueLifecycle::SharedCancellation => Some(CANCELLATION_RETAIN),
    }
}

pub const fn inline_copy_release_symbol(
    ty: crate::inline_value::InlineValueType,
) -> Option<&'static str> {
    match ty.lifecycle() {
        crate::inline_value::InlineValueLifecycle::Trivial => None,
        crate::inline_value::InlineValueLifecycle::SharedCancellation => Some(CANCELLATION_RELEASE),
    }
}

pub const CHECKED_IO_READ_LINE: u8 = 0;
pub const CHECKED_IO_READ_FILE_TEXT: u8 = 1;
pub const CHECKED_IO_READ_FILE_BYTES: u8 = 2;
pub const CHECKED_IO_READ_STDIN_BYTES: u8 = 3;
pub const CHECKED_IO_WRITE_FILE: u8 = 4;
pub const CHECKED_IO_APPEND_FILE: u8 = 5;
pub const CHECKED_IO_WRITE_STDOUT: u8 = 6;
pub const CHECKED_IO_WRITE_STDERR: u8 = 7;
pub const CHECKED_IO_NEW_READINESS_SET: u8 = 8;

pub const CHECKED_IO_META_OPERATION_SHIFT: u32 = 0;
pub const CHECKED_IO_META_TARGET_SHIFT: u32 = 8;
pub const CHECKED_IO_META_REASON_SHIFT: u32 = 16;
pub const CHECKED_IO_META_KIND_SHIFT: u32 = 24;
pub const CHECKED_IO_META_HAS_SYSTEM_CODE_SHIFT: u32 = 32;
pub const CHECKED_IO_META_HAS_INVALID_COUNT_SHIFT: u32 = 33;
pub const CHECKED_IO_META_HAS_TRANSFERRED_COUNT_SHIFT: u32 = 34;
pub const CHECKED_IO_ERROR_IO: u8 = 0;
pub const CHECKED_IO_ERROR_INVALID_UTF8: u8 = 1;
pub const STRING_FROM_I64: &str = "dr_v1_string_from_i64";
pub const STRING_FROM_U64: &str = "dr_v1_string_from_u64";
pub const STRING_FROM_F32: &str = "dr_v1_string_from_f32";
pub const STRING_FROM_F64: &str = "dr_v1_string_from_f64";
pub const STRING_FROM_BOOL: &str = "dr_v1_string_from_bool";
pub const STRING_ASSERTION_QUOTE: &str = "dr_v4_string_assertion_quote";
pub const STRING_ASSERTION_DIFFERENCE: &str = "dr_v4_string_assertion_difference";
pub const BYTES_ASSERTION_DIFFERENCE: &str = "dr_v4_bytes_assertion_difference";
pub const COLLECTION_ASSERTION_COUNT_DIFFERENCE: &str =
    "dr_v4_collection_assertion_count_difference";
pub const ERROR_ASSERTION_PRESENTATION: &str = "dr_v4_error_assertion_presentation";
pub const COLLECTION_ASSERTION_PRESENTATION: &str = "dr_v4_collection_assertion_presentation";

pub const ASSERTION_PRESENT_OPAQUE: i64 = 0;
pub const ASSERTION_PRESENT_BOOL: i64 = 1;
pub const ASSERTION_PRESENT_I8: i64 = 2;
pub const ASSERTION_PRESENT_I16: i64 = 3;
pub const ASSERTION_PRESENT_I32: i64 = 4;
pub const ASSERTION_PRESENT_I64: i64 = 5;
pub const ASSERTION_PRESENT_U8: i64 = 6;
pub const ASSERTION_PRESENT_U16: i64 = 7;
pub const ASSERTION_PRESENT_U32: i64 = 8;
pub const ASSERTION_PRESENT_U64: i64 = 9;
pub const ASSERTION_PRESENT_F32: i64 = 10;
pub const ASSERTION_PRESENT_F64: i64 = 11;
pub const ASSERTION_PRESENT_STRING: i64 = 12;
pub const ASSERTION_PRESENT_ENUM: i64 = 13;

pub const fn assertion_collection_kind(kind: mir::CollectionKind) -> i64 {
    match kind {
        mir::CollectionKind::Bytes => 0,
        mir::CollectionKind::TypedArray => 1,
        mir::CollectionKind::List => 2,
        mir::CollectionKind::Dictionary => 3,
        mir::CollectionKind::SortedDictionary => 4,
        mir::CollectionKind::Set => 5,
        mir::CollectionKind::SortedSet => 6,
        mir::CollectionKind::PriorityQueue => 7,
        mir::CollectionKind::Deque => 8,
        // Checking gives owned foreign strings no assertion presentation,
        // and validation rejects one.
        mir::CollectionKind::ForeignString(_) => 9,
    }
}

pub const fn assertion_presentation_kind(ty: mir::Type) -> i64 {
    use crate::numeric::{FloatType, IntegerType};
    use mir::{ScalarType, Type};
    match ty {
        Type::Scalar(ScalarType::Bool) | Type::NullableScalar(ScalarType::Bool) => {
            ASSERTION_PRESENT_BOOL
        }
        Type::Scalar(ScalarType::Integer(IntegerType::Int8))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::Int8)) => ASSERTION_PRESENT_I8,
        Type::Scalar(ScalarType::Integer(IntegerType::Int16))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::Int16)) => ASSERTION_PRESENT_I16,
        Type::Scalar(ScalarType::Integer(IntegerType::Int32))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::Int32)) => ASSERTION_PRESENT_I32,
        Type::Scalar(ScalarType::Integer(IntegerType::Int64))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::Int64)) => ASSERTION_PRESENT_I64,
        Type::Scalar(ScalarType::Integer(IntegerType::UInt8))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::UInt8)) => ASSERTION_PRESENT_U8,
        Type::Scalar(ScalarType::Integer(IntegerType::UInt16))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::UInt16)) => ASSERTION_PRESENT_U16,
        Type::Scalar(ScalarType::Integer(IntegerType::UInt32))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::UInt32)) => ASSERTION_PRESENT_U32,
        Type::Scalar(ScalarType::Integer(IntegerType::UInt64))
        | Type::NullableScalar(ScalarType::Integer(IntegerType::UInt64)) => ASSERTION_PRESENT_U64,
        Type::Scalar(ScalarType::Float(FloatType::Float32))
        | Type::NullableScalar(ScalarType::Float(FloatType::Float32)) => ASSERTION_PRESENT_F32,
        Type::Scalar(ScalarType::Float(FloatType::Float64))
        | Type::NullableScalar(ScalarType::Float(FloatType::Float64)) => ASSERTION_PRESENT_F64,
        Type::String | Type::NullableString => ASSERTION_PRESENT_STRING,
        Type::Scalar(ScalarType::Enum(_)) | Type::NullableScalar(ScalarType::Enum(_)) => {
            ASSERTION_PRESENT_ENUM
        }
        _ => ASSERTION_PRESENT_OPAQUE,
    }
}
pub const CLASS_ALLOCATE: &str = "dr_v2_class_allocate";
pub const CLASS_FREE: &str = "dr_v1_class_free";
pub const CLOSURE_ENVIRONMENT_ALLOCATE: &str = "dr_v1_closure_environment_allocate";
pub const CLOSURE_ENVIRONMENT_FREE: &str = "dr_v1_closure_environment_free";
pub const SHARED_ALLOCATE: &str = "dr_v1_shared_allocate";
pub const SHARED_FREE: &str = "dr_v1_shared_free";
pub const SHARED_CREATE: &str = "dr_v3_shared_create";
pub const SHARED_RETAIN: &str = "dr_v2_shared_retain";
pub const SHARED_RELEASE: &str = "dr_v2_shared_release";
pub const SHARED_CREATE_WEAK: &str = "dr_v2_shared_create_weak";
pub const SHARED_RELEASE_WEAK: &str = "dr_v1_shared_release_weak";
pub const SHARED_ACQUIRE: &str = "dr_v2_shared_acquire";
pub const SHARED_PAYLOAD: &str = "dr_v1_shared_payload";
pub const SHARED_PAYLOAD_DESCRIPTOR: &str = "dr_v3_shared_payload_descriptor";
pub const WRITABLE_SHARED_CREATE: &str = "dr_v3_writable_shared_create";
pub const WRITABLE_SHARED_RETAIN: &str = "dr_v2_writable_shared_retain";
pub const WRITABLE_SHARED_RELEASE: &str = "dr_v2_writable_shared_release";
pub const WRITABLE_SHARED_CREATE_WEAK: &str = "dr_v2_writable_shared_create_weak";
pub const WRITABLE_SHARED_RELEASE_WEAK: &str = "dr_v1_writable_shared_release_weak";
pub const WRITABLE_SHARED_ACQUIRE: &str = "dr_v2_writable_shared_acquire";
pub const WRITABLE_SHARED_ACQUIRE_READONLY_ACCESS: &str =
    "dr_v2_writable_shared_acquire_readonly_access";
pub const WRITABLE_SHARED_ACQUIRE_WRITABLE_ACCESS: &str =
    "dr_v2_writable_shared_acquire_writable_access";
pub const WRITABLE_SHARED_RELEASE_READONLY_ACCESS: &str =
    "dr_v2_writable_shared_release_readonly_access";
pub const WRITABLE_SHARED_RELEASE_WRITABLE_ACCESS: &str =
    "dr_v2_writable_shared_release_writable_access";
pub const WRITABLE_SHARED_READONLY_PAYLOAD: &str = "dr_v1_writable_shared_readonly_payload";
pub const WRITABLE_SHARED_WRITABLE_PAYLOAD: &str = "dr_v1_writable_shared_writable_payload";
pub const WRITABLE_SHARED_PAYLOAD_DESCRIPTOR: &str = "dr_v3_writable_shared_payload_descriptor";
pub const MIXED_NEW: &str = "dr_v1_mixed_new";
pub const MIXED_NEW_BORROWED: &str = "dr_v1_mixed_new_borrowed";
pub const MIXED_NEW_AGGREGATE: &str = "dr_v2_mixed_new_aggregate";
pub const MIXED_NEW_AGGREGATE_BORROWED: &str = "dr_v3_mixed_new_aggregate_borrowed";
pub const MIXED_CLONE_OWNED: &str = "dr_v1_mixed_clone_owned";
pub const MIXED_RELEASE_OWNED: &str = "dr_v1_mixed_release_owned";
pub const MIXED_FREE: &str = "dr_v1_mixed_free";
pub const MIXED_TAG: &str = "dr_v1_mixed_tag";
pub const MIXED_TYPE_ID: &str = "dr_v1_mixed_type_id";
pub const MIXED_PAYLOAD: &str = "dr_v1_mixed_payload";
pub const COLLECTION_NEW: &str = "dr_v1_collection_new";
pub const COLLECTION_ITERATOR_NEW: &str = "dr_v1_collection_iterator_new";
pub const COLLECTION_ITERATOR_DROP: &str = "dr_v1_collection_iterator_drop";
pub const COLLECTION_ITERATOR_SOURCE: &str = "dr_v1_collection_iterator_source";
pub const COLLECTION_ITERATOR_POSITION: &str = "dr_v1_collection_iterator_position";
pub const COLLECTION_ITERATOR_ADVANCE: &str = "dr_v1_collection_iterator_advance";
pub const CORE_COLLECTION_NEW: &str = "dr_v1_core_collection_new";
pub const CORE_COLLECTION_INSERT: &str = "dr_v1_core_collection_insert";
pub const CORE_COLLECTION_REMOVE: &str = "dr_v1_core_collection_remove";
pub const CORE_COLLECTION_SWAP: &str = "dr_v1_core_collection_swap";
pub const CORE_COLLECTION_KEY_AT: &str = "dr_v1_core_collection_key_at";
pub const CORE_COLLECTION_HASH_NEXT: &str = "dr_v1_core_collection_hash_next";
pub const CORE_COLLECTION_HASH_POSITION: &str = "dr_v1_core_collection_hash_position";
pub const COLLECTION_STAGE26_NEW: &str = "dr_v2_collection_new";
pub const COLLECTION_AGGREGATE_NEW: &str = "dr_v4_collection_new_aggregate";
pub const COLLECTION_AGGREGATE_VALUE_AT: &str = "dr_v4_collection_aggregate_value_at";
pub const COLLECTION_BORROW_SLOT: &str = "dr_v1_collection_borrow_slot";
pub const COLLECTION_AGGREGATE_PUSH_SLOT: &str = "dr_v4_collection_aggregate_push_slot";
pub const COLLECTION_AGGREGATE_PUSH_FRONT_SLOT: &str = "dr_v4_collection_aggregate_push_front_slot";
pub const COLLECTION_AGGREGATE_INSERT_SLOT: &str = "dr_v4_collection_aggregate_insert_slot";
pub const COLLECTION_AGGREGATE_REMOVE_AT_INTO: &str = "dr_v4_collection_aggregate_remove_at_into";
pub const COLLECTION_AGGREGATE_POP_INTO: &str = "dr_v4_collection_aggregate_pop_into";
pub const COLLECTION_AGGREGATE_KEYED_SET_SLOT: &str = "dr_v4_collection_aggregate_keyed_set_slot";
pub const COLLECTION_AGGREGATE_KEYED_REMOVE_INTO: &str =
    "dr_v4_collection_aggregate_keyed_remove_into";
pub const COLLECTION_AGGREGATE_NULLABLE_ACCESS_INTO: &str =
    "dr_v4_collection_aggregate_nullable_access_into";

pub const fn nullable_collection_access_code(
    access: crate::mir::NullableCollectionAccess,
) -> Option<u8> {
    match access {
        crate::mir::NullableCollectionAccess::Get => Some(0),
        crate::mir::NullableCollectionAccess::Index => None,
        crate::mir::NullableCollectionAccess::Remove => Some(1),
        crate::mir::NullableCollectionAccess::First => Some(2),
        crate::mir::NullableCollectionAccess::Last => Some(3),
        crate::mir::NullableCollectionAccess::Pop => Some(4),
        crate::mir::NullableCollectionAccess::PopFront => Some(5),
        crate::mir::NullableCollectionAccess::PopBack => Some(6),
        crate::mir::NullableCollectionAccess::At => Some(7),
        crate::mir::NullableCollectionAccess::RemoveAt => Some(8),
    }
}

/// Read-only slot selection shares the nullable access codes. Checked indexing
/// is distinct: unlike optional reads, an absent entry must report its normal
/// bounds/key diagnostic. Removing operations cannot lend storage they erase.
pub const fn collection_borrow_access_code(
    access: crate::mir::NullableCollectionAccess,
) -> Option<u8> {
    match access {
        crate::mir::NullableCollectionAccess::Index => Some(9),
        crate::mir::NullableCollectionAccess::Get
        | crate::mir::NullableCollectionAccess::First
        | crate::mir::NullableCollectionAccess::Last
        | crate::mir::NullableCollectionAccess::At => nullable_collection_access_code(access),
        _ => None,
    }
}
pub const COLLECTION_STAGE26_FINALIZE: &str = "dr_v2_collection_finalize";
pub const COLLECTION_STAGE26_FROM_COPY: &str = "dr_v2_collection_from_copy";
pub const COLLECTION_FILL_WORD: &str = "dr_v2_collection_fill_word";
pub const COLLECTION_CONSTRUCTION_CAPACITY: &str = "dr_v6_collection_construction_capacity";
pub const COLLECTION_FILL_VALUE: &str = "dr_v6_collection_fill_value";
pub const COLLECTION_STRING_POSITION: &str = "dr_v7_collection_string_position";
pub const COLLECTION_INITIALIZE_KEY: &str = "dr_v5_collection_initialize_key";
pub const COLLECTION_FILL_STRING: &str = "dr_v2_collection_fill_string";
pub const COLLECTION_FREE: &str = "dr_v1_collection_free";
pub const COLLECTION_RESET_AFTER_CLEANUP: &str = "dr_v2_collection_reset_after_cleanup";
pub const COLLECTION_DETACH_FOR_CLEANUP: &str = "dr_v3_collection_detach_for_cleanup";
pub const COLLECTION_FINISH_DETACHED_CLEANUP: &str = "dr_v3_collection_finish_detached_cleanup";
pub const COLLECTION_LENGTH: &str = "dr_v1_collection_length";
pub const COLLECTION_PUSH: &str = "dr_v1_collection_push";
pub const COLLECTION_PUSH_NULLABLE: &str = "dr_v2_collection_push_nullable";
pub const COLLECTION_PUSH_FRONT: &str = "dr_v2_collection_push_front";
pub const COLLECTION_PUSH_FRONT_NULLABLE: &str = "dr_v2_collection_push_front_nullable";
pub const COLLECTION_INSERT_AT: &str = "dr_v2_collection_insert_at";
pub const COLLECTION_INSERT_AT_NULLABLE: &str = "dr_v2_collection_insert_at_nullable";
pub const COLLECTION_REMOVE_AT: &str = "dr_v2_collection_remove_at";
pub const COLLECTION_POP: &str = "dr_v1_collection_pop";
pub const COLLECTION_PUSH_UNIQUE: &str = "dr_v2_collection_push_unique";
pub const COLLECTION_REMOVE_VALUE: &str = "dr_v2_collection_remove_value";
pub const COLLECTION_INDEX_OF: &str = "dr_v2_collection_index_of";
pub const COLLECTION_SET_ALGEBRA: &str = "dr_v1_collection_set_algebra";
pub const COLLECTION_VALUE_AT: &str = "dr_v2_collection_value_at";
pub const COLLECTION_KEY_AT: &str = "dr_v2_collection_key_at";
pub const COLLECTION_SET_AT: &str = "dr_v2_collection_set_at";
pub const COLLECTION_SET_AT_NULLABLE: &str = "dr_v2_collection_set_at_nullable";
pub const COLLECTION_KEYED_GET: &str = "dr_v1_collection_keyed_get";
pub const COLLECTION_KEYED_GET_NULLABLE: &str = "dr_v2_collection_keyed_get_nullable";
pub const COLLECTION_KEYED_SET: &str = "dr_v1_collection_keyed_set";
pub const COLLECTION_KEYED_SET_NULLABLE: &str = "dr_v2_collection_keyed_set_nullable";
pub const COLLECTION_KEYED_HAS: &str = "dr_v1_collection_keyed_has";
pub const COLLECTION_KEYED_REMOVE: &str = "dr_v1_collection_keyed_remove";
pub const COLLECTION_NULLABLE_ACCESS: &str = "dr_v1_collection_nullable_access";
pub const COLLECTION_CONTAINS: &str = "dr_v2_collection_contains";

pub const COLLECTION_COMPARE_WORD: u8 = 0;
pub const COLLECTION_COMPARE_STRING: u8 = 1;
pub const COLLECTION_COMPARE_FLOAT32: u8 = 2;
pub const COLLECTION_COMPARE_FLOAT64: u8 = 3;
pub const COLLECTION_COMPARE_SIGNED_8: u8 = 4;
pub const COLLECTION_COMPARE_SIGNED_16: u8 = 5;
pub const COLLECTION_COMPARE_SIGNED_32: u8 = 6;
pub const COLLECTION_COMPARE_SIGNED_64: u8 = 7;
pub const COLLECTION_COMPARE_UNSIGNED_8: u8 = 8;
pub const COLLECTION_COMPARE_UNSIGNED_16: u8 = 9;
pub const COLLECTION_COMPARE_UNSIGNED_32: u8 = 10;
pub const COLLECTION_COMPARE_UNSIGNED_64: u8 = 11;
pub const COLLECTION_COMPARE_BOOL: u8 = 12;

pub const COLLECTION_KIND_SORTED_DICTIONARY: u8 = 1;
pub const COLLECTION_KIND_SORTED_SET: u8 = 2;
pub const COLLECTION_KIND_PRIORITY_QUEUE: u8 = 3;
pub const COLLECTION_KIND_DEQUE: u8 = 4;

pub const BYTES_LENGTH_FIELD: u32 = 0;
pub const BYTES_DATA_FIELD: u32 = 1;

pub const COLLECTION_LENGTH_FIELD: u32 = 0;
pub const COLLECTION_CAPACITY_FIELD: u32 = 1;
pub const COLLECTION_KEYS_FIELD: u32 = 2;
pub const COLLECTION_VALUES_FIELD: u32 = 3;
pub const COLLECTION_KEYED_FIELD: u32 = 4;
pub const COLLECTION_FIXED_FIELD: u32 = 5;
pub const COLLECTION_VALUE_WIDTH_FIELD: u32 = 6;
pub const COLLECTION_KIND_FIELD: u32 = 7;
pub const COLLECTION_VALUE_NULLABLE_FIELD: u32 = 10;
pub const COLLECTION_HEAD_FIELD: u32 = 11;
pub const COLLECTION_INDEX_FIELD: u32 = 12;
pub const COLLECTION_INDEX_SLOTS_FIELD: u32 = 13;
pub const COLLECTION_INDEX_KIND_FIELD: u32 = 14;
pub const COLLECTION_INDEX_KEYED_FIELD: u32 = 15;
pub const COLLECTION_VALUE_SIZE_FIELD: u32 = 16;
pub const COLLECTION_VALUE_STRIDE_FIELD: u32 = 17;
pub const COLLECTION_VALUE_ALIGNMENT_FIELD: u32 = 18;
pub const COLLECTION_AGGREGATE_FIELD: u32 = 19;
/// How the runtime hashes a word for a membership index.
pub const COLLECTION_HASH_SHIFT: u32 = 33;
pub const COLLECTION_HASH_FACTOR: u64 = 0xff51_afd7_ed55_8ccd;

pub const fn collection_header_size(pointer_bytes: u32) -> u32 {
    let prefix = align_to(4 * pointer_bytes + 7, pointer_bytes);
    let legacy = align_to(prefix + 3 * pointer_bytes + 2, pointer_bytes);
    let aggregate = align_to(legacy + 3 * pointer_bytes + 1, pointer_bytes);
    align_to(aggregate + 2 * pointer_bytes + 1, pointer_bytes)
}

const fn align_to(value: u32, alignment: u32) -> u32 {
    value.div_ceil(alignment) * alignment
}

pub const fn stage26_collection_kind(kind: mir::CollectionKind) -> Option<u8> {
    match kind {
        mir::CollectionKind::SortedDictionary => Some(COLLECTION_KIND_SORTED_DICTIONARY),
        mir::CollectionKind::SortedSet => Some(COLLECTION_KIND_SORTED_SET),
        mir::CollectionKind::PriorityQueue => Some(COLLECTION_KIND_PRIORITY_QUEUE),
        mir::CollectionKind::Deque => Some(COLLECTION_KIND_DEQUE),
        _ => None,
    }
}

pub const fn collection_comparator_code(comparator: mir::CollectionComparator) -> u8 {
    match comparator {
        mir::CollectionComparator::Core => u8::MAX,
        mir::CollectionComparator::SignedInteger(8) => COLLECTION_COMPARE_SIGNED_8,
        mir::CollectionComparator::SignedInteger(16) => COLLECTION_COMPARE_SIGNED_16,
        mir::CollectionComparator::SignedInteger(32) => COLLECTION_COMPARE_SIGNED_32,
        mir::CollectionComparator::SignedInteger(64) => COLLECTION_COMPARE_SIGNED_64,
        mir::CollectionComparator::UnsignedInteger(8) => COLLECTION_COMPARE_UNSIGNED_8,
        mir::CollectionComparator::UnsignedInteger(16) => COLLECTION_COMPARE_UNSIGNED_16,
        mir::CollectionComparator::UnsignedInteger(32) => COLLECTION_COMPARE_UNSIGNED_32,
        mir::CollectionComparator::UnsignedInteger(64) => COLLECTION_COMPARE_UNSIGNED_64,
        mir::CollectionComparator::Bool => COLLECTION_COMPARE_BOOL,
        mir::CollectionComparator::StringBytes => COLLECTION_COMPARE_STRING,
        mir::CollectionComparator::SignedInteger(_)
        | mir::CollectionComparator::UnsignedInteger(_) => COLLECTION_COMPARE_WORD,
    }
}

pub const MIXED_TAG_BOOL: u8 = 1;
pub const MIXED_TAG_INT8: u8 = 2;
pub const MIXED_TAG_INT16: u8 = 3;
pub const MIXED_TAG_INT32: u8 = 4;
pub const MIXED_TAG_INT64: u8 = 5;
pub const MIXED_TAG_UINT8: u8 = 6;
pub const MIXED_TAG_UINT16: u8 = 7;
pub const MIXED_TAG_UINT32: u8 = 8;
pub const MIXED_TAG_UINT64: u8 = 9;
pub const MIXED_TAG_FLOAT32: u8 = 10;
pub const MIXED_TAG_FLOAT64: u8 = 11;
pub const MIXED_TAG_STRING: u8 = 12;
pub const MIXED_TAG_CLASS: u8 = 13;
pub const MIXED_TAG_ENUM: u8 = 14;
pub const MIXED_TAG_PAYLOAD_ENUM: u8 = 15;
pub const MIXED_TAG_INTERFACE: u8 = 16;
pub const MIXED_TAG_FUNCTION: u8 = 17;
pub const MIXED_TAG_INLINE: u8 = 18;
/// A data or C function pointer; the type id is its `PointerTypeId`.
pub const MIXED_TAG_POINTER: u8 = 19;
/// A foreign struct or union, boxed as a copy of its C layout; the type id is
/// its `ForeignAggregateId`.
pub const MIXED_TAG_FOREIGN_AGGREGATE: u8 = 20;
/// A C boundary value; the type id is its `CBoundaryType` position.
pub const MIXED_TAG_BOUNDARY: u8 = 21;

pub const fn collection_value_width(ty: mir::Type, pointer_width: u8) -> Option<u8> {
    if ty.shared_interface().is_some() {
        return pointer_width.checked_mul(2);
    }
    match ty {
        mir::Type::Scalar(mir::ScalarType::Bool) => Some(1),
        mir::Type::Scalar(mir::ScalarType::Integer(ty)) => Some(ty.storage_bytes() as u8),
        mir::Type::Scalar(mir::ScalarType::Float(crate::numeric::FloatType::Float32)) => Some(4),
        mir::Type::Scalar(mir::ScalarType::Float(crate::numeric::FloatType::Float64)) => Some(8),
        mir::Type::Scalar(mir::ScalarType::Enum(_)) => Some(4),
        mir::Type::Scalar(mir::ScalarType::Inline(ty)) => Some(ty.storage_bytes() as u8),
        mir::Type::String
        | mir::Type::Mixed
        | mir::Type::Class(_)
        | mir::Type::NullableString
        | mir::Type::NullableMixed
        | mir::Type::NullableClass(_)
        | mir::Type::SharedReference(_)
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
        | mir::Type::NullableWritableSharedReferenceAccess(_)
        | mir::Type::Collection(_)
        | mir::Type::NullableCollection(_) => Some(pointer_width),
        mir::Type::Interface(_) | mir::Type::NullableInterface(_) => pointer_width.checked_mul(2),
        mir::Type::Region(_) => pointer_width.checked_mul(2),
        // An empty region may have a null data pointer and is still present.
        mir::Type::NullableRegion(_) => pointer_width.checked_mul(3),
        mir::Type::Function(_) | mir::Type::NullableFunction(_) => pointer_width.checked_mul(2),
        mir::Type::ClosureEnvironment(_) => Some(pointer_width),
        // A null pointer is address zero, so `?Pointer<T>` is stored as its
        // word and the runtime reads zero as absent.
        mir::Type::NullableScalar(scalar)
            if crate::native_closure_abi::nullable_scalar_is_zero_is_null(scalar) =>
        {
            Some(pointer_width)
        }
        mir::Type::NullableScalar(mir::ScalarType::Inline(ty)) => {
            let payload_width = ty.storage_bytes() as u8;
            Some(if payload_width > pointer_width {
                payload_width * 2
            } else {
                pointer_width * 2
            })
        }
        mir::Type::NullableScalar(_) => Some(16),
        mir::Type::PayloadEnum(_)
        | mir::Type::NullablePayloadEnum(_)
        | mir::Type::ForeignAggregate(_)
        | mir::Type::NullableForeignAggregate(_) => None,
    }
}

/// How a `T[]` stores one element, which its regions share (Decision 0148
/// section 8): at `width` bytes as a word, or by address when `width` is
/// zero, `size` bytes aligned to `align`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrayElementStorage {
    pub width: u8,
    pub size: u32,
    pub align: u32,
    /// The runtime reads the word's presence as well as its value.
    pub nullable: bool,
}

impl ArrayElementStorage {
    /// The storage of elements of type `element` on a target with
    /// `pointer_bytes` wide pointers.
    pub fn of(program: &mir::Program, element: mir::Type, pointer_bytes: u32) -> Option<Self> {
        if mir::InlineElementStorage::of(element).is_some()
            || collection_uses_aggregate_storage(program, element)
        {
            let layout = crate::native_closure_abi::value_layout(program, element, pointer_bytes);
            return Some(Self {
                width: 0,
                size: layout.size,
                align: layout.align,
                nullable: false,
            });
        }
        let width = collection_value_width(element, u8::try_from(pointer_bytes).ok()?)?;
        Some(Self {
            width,
            size: u32::from(width),
            align: u32::from(width).min(8),
            nullable: nullable_payload_type(element).is_some(),
        })
    }

    /// The bytes from one element to the next.
    pub const fn stride(self) -> u32 {
        align_to(self.size, self.align)
    }
}

/// The size and alignment of the elements of type `element` in memory that
/// is C's as well as Doria's: a region over foreign memory, a fixed-length
/// array field, and the region slot of a native companion (Decision 0148
/// sections 6, 8 and 23). These are values copied bit for bit at their own
/// width: the integers (with the C boundary types), floats, `bool`, unit
/// and backed enum tags, pointers and nullable pointers, the inline values
/// with no cleanup, and foreign structs and unions, whose C size is a
/// multiple of their alignment. `T[]` stores the same bytes. `None` for an
/// element type with a representation only Doria reads.
pub fn foreign_element_layout(element: mir::Type) -> Option<(usize, usize)> {
    match element {
        // A scalar's alignment is its width; pointer width does not enter it.
        mir::Type::Scalar(
            mir::ScalarType::Integer(_)
            | mir::ScalarType::Float(_)
            | mir::ScalarType::Bool
            | mir::ScalarType::Enum(_),
        ) => scalar_element_layout(element),
        mir::Type::Scalar(mir::ScalarType::Inline(ty)) if !ty.requires_owned_cleanup() => {
            scalar_element_layout(element)
        }
        // `?Pointer<T>` is one word, null at zero (section 3), so C reads
        // an array of nullable pointers as `T **`.
        mir::Type::NullableScalar(scalar)
            if crate::native_closure_abi::nullable_scalar_is_zero_is_null(scalar) =>
        {
            scalar_element_layout(element)
        }
        mir::Type::ForeignAggregate(ty) => Some((
            usize::try_from(ty.size).ok()?,
            usize::try_from(ty.align).ok()?,
        )),
        _ => None,
    }
}

fn scalar_element_layout(element: mir::Type) -> Option<(usize, usize)> {
    collection_value_width(element, 8)
        .map(usize::from)
        .map(|width| (width, width))
}

/// Whether copying an element of type `element` is copying its bytes: the
/// element is `Copy` and holds no reference a copy would have to retain.
/// `copyFrom` moves such elements as one block of memory.
pub fn element_copies_as_bytes(element: mir::Type) -> bool {
    match element {
        mir::Type::Scalar(mir::ScalarType::Inline(ty))
        | mir::Type::NullableScalar(mir::ScalarType::Inline(ty)) => !ty.requires_owned_cleanup(),
        mir::Type::Scalar(_)
        | mir::Type::NullableScalar(_)
        | mir::Type::ForeignAggregate(_)
        | mir::Type::NullableForeignAggregate(_) => true,
        _ => false,
    }
}

/// The element type of the typed array region `region`; `None` for a byte
/// region.
pub fn array_region_element(program: &mir::Program, region: mir::RegionType) -> Option<mir::Type> {
    let array = program.collection_types.get(region.array?.0)?;
    (array.kind == mir::CollectionKind::TypedArray).then_some(array.value)
}

pub const fn nullable_payload_type(ty: mir::Type) -> Option<mir::Type> {
    match ty {
        mir::Type::NullableScalar(value) => Some(mir::Type::Scalar(value)),
        mir::Type::NullableString => Some(mir::Type::String),
        mir::Type::NullableMixed => Some(mir::Type::Mixed),
        mir::Type::NullableInterface(interface) => Some(mir::Type::Interface(interface)),
        mir::Type::NullableClass(value) => Some(mir::Type::Class(value)),
        mir::Type::NullableSharedReference(value) => Some(mir::Type::SharedReference(value)),
        mir::Type::NullableWeakReference(value) => Some(mir::Type::WeakReference(value)),
        mir::Type::NullableWritableSharedReference(value) => {
            Some(mir::Type::WritableSharedReference(value))
        }
        mir::Type::NullableWritableWeakReference(value) => {
            Some(mir::Type::WritableWeakReference(value))
        }
        mir::Type::NullableReadonlySharedReferenceAccess(value) => {
            Some(mir::Type::ReadonlySharedReferenceAccess(value))
        }
        mir::Type::NullableWritableSharedReferenceAccess(value) => {
            Some(mir::Type::WritableSharedReferenceAccess(value))
        }
        mir::Type::NullableCollection(value) => Some(mir::Type::Collection(value)),
        mir::Type::NullableRegion(kind) => Some(mir::Type::Region(kind)),
        mir::Type::NullableFunction(value) => Some(mir::Type::Function(value)),
        mir::Type::NullablePayloadEnum(value) => Some(mir::Type::PayloadEnum(value)),
        mir::Type::NullableForeignAggregate(value) => Some(mir::Type::ForeignAggregate(value)),
        _ => None,
    }
}

pub fn function_symbol(function: &mir::Function) -> String {
    let sanitized = function
        .name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("__doria_fn_{}_{}", function.id.0, sanitized)
}

/// The C size, equal to its alignment, of a scalar a pointer reads and
/// writes (Decision 0148 section 4); `None` for a scalar without a C layout.
/// The size and alignment of the companion slot holding `value`, a local
/// of type `ty` (Decision 0148 section 23, entry ABI version 1). A native
/// value has its native layout, a nullable one with its presence
/// (`native_closure_abi::type_layout`); a string, buffer, region or foreign
/// string slot is `{const void *data; size_t length}`. A host token has no
/// slot: it stays in the host frame.
pub fn companion_slot_layout(value: mir::UnsafeRegionValue, ty: mir::Type) -> Option<(u64, u64)> {
    const WORD: u64 = 8;
    match value.kind {
        mir::UnsafeRegionValueKind::Native => {
            let layout = crate::native_closure_abi::type_layout(ty, WORD as u32);
            Some((u64::from(layout.size), u64::from(layout.align)))
        }
        mir::UnsafeRegionValueKind::Text
        | mir::UnsafeRegionValueKind::Buffer
        | mir::UnsafeRegionValueKind::Region
        | mir::UnsafeRegionValueKind::ForeignString => Some((2 * WORD, WORD)),
        mir::UnsafeRegionValueKind::HostToken => None,
    }
}

/// The `int32` index ending an `outputs` record or a terminator host
/// operation's results.
pub const COMPANION_INDEX_LAYOUT: (u64, u64) = (4, 4);

/// The size and alignment of a value a pointer reads or writes (Decision
/// 0148 section 4): a scalar with a C layout, whose alignment is its size,
/// or a foreign struct or union with its C layout.
pub(crate) const fn pointee_layout(ty: crate::mir::Type) -> Option<(u64, u64)> {
    match ty {
        crate::mir::Type::Scalar(scalar) => match pointee_scalar_size(scalar) {
            Some(size) => Some((size, size)),
            None => None,
        },
        // A nullable pointer is stored as its word.
        crate::mir::Type::NullableScalar(scalar)
            if crate::native_closure_abi::nullable_scalar_is_zero_is_null(scalar) =>
        {
            match pointee_scalar_size(scalar) {
                Some(size) => Some((size, size)),
                None => None,
            }
        }
        crate::mir::Type::ForeignAggregate(aggregate) => {
            Some((aggregate.size as u64, aggregate.align as u64))
        }
        _ => None,
    }
}

pub(crate) const fn pointee_scalar_size(scalar: crate::mir::ScalarType) -> Option<u64> {
    use crate::mir::ScalarType;
    match scalar {
        ScalarType::Integer(ty) => Some(ty.storage_bytes() as u64),
        ScalarType::Float(ty) => Some(ty.storage_bytes() as u64),
        ScalarType::Bool => Some(1),
        ScalarType::Inline(crate::inline_value::InlineValueType::Pointer) => Some(8),
        ScalarType::Inline(_) | ScalarType::Enum(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{collection_header_size, collection_value_width, nullable_payload_type};
    use crate::mir::{InterfaceTypeId, Type};

    #[test]
    fn nullable_call_results_only_reuse_identical_carrier_layouts() {
        use crate::class_layout::ClassId;
        use crate::mir::{ReturnType, ScalarType};
        let value = ReturnType::Value;
        let payload_enum = crate::mir::PayloadEnumType {
            id: crate::enums::EnumId(0),
            capabilities: crate::enums::EnumCapabilities {
                copy: true,
                trivial_copy: false,
                needs_drop: true,
                equality: true,
            },
            size: 16,
            align: 8,
            nullable_size: 24,
            nullable_payload_offset: 8,
        };
        assert_eq!(
            nullable_payload_type(Type::NullablePayloadEnum(payload_enum)),
            Some(Type::PayloadEnum(payload_enum))
        );
        for ty in [
            Type::Class(ClassId(0)),
            Type::Interface(InterfaceTypeId(1)),
            Type::Mixed,
        ] {
            assert!(super::call_result_uses_same_carrier(value(ty), value(ty)));
        }
        for (source, target) in [
            (Type::NullableClass(ClassId(0)), Type::Class(ClassId(0))),
            (
                Type::NullableInterface(InterfaceTypeId(1)),
                Type::Interface(InterfaceTypeId(1)),
            ),
            (Type::NullableMixed, Type::Mixed),
        ] {
            assert!(super::call_result_uses_same_carrier(
                value(source),
                value(target)
            ));
            assert!(!super::call_result_uses_same_carrier(
                value(target),
                value(source)
            ));
        }
        for (source, target) in [
            (
                Type::NullableScalar(ScalarType::Bool),
                Type::Scalar(ScalarType::Bool),
            ),
            (Type::NullableString, Type::String),
            (
                Type::NullablePayloadEnum(payload_enum),
                Type::PayloadEnum(payload_enum),
            ),
            (Type::Interface(InterfaceTypeId(1)), Type::Class(ClassId(0))),
            (Type::Class(ClassId(0)), Type::Class(ClassId(1))),
        ] {
            assert!(!super::call_result_uses_same_carrier(
                value(source),
                value(target)
            ));
        }
    }

    #[test]
    fn inline_copy_claim_operations_share_one_lifecycle_owner() {
        use crate::class_layout::ClassId;
        use crate::inline_value::InlineValueType;
        let token = InlineValueType::CancellationToken(ClassId(7));
        assert_eq!(
            super::inline_copy_retain_symbol(token),
            Some(super::CANCELLATION_RETAIN)
        );
        assert_eq!(
            super::inline_copy_release_symbol(token),
            Some(super::CANCELLATION_RELEASE)
        );
        for value in [
            InlineValueType::Duration,
            InlineValueType::Deadline,
            InlineValueType::RegistrationKey(ClassId(7)),
            InlineValueType::ReadTransferKey(ClassId(7)),
            InlineValueType::WriteTransferKey(ClassId(7)),
            InlineValueType::WatchKey(ClassId(7)),
            InlineValueType::WatchSource(ClassId(7)),
        ] {
            assert_eq!(super::inline_copy_retain_symbol(value), None);
            assert_eq!(super::inline_copy_release_symbol(value), None);
        }
    }

    #[test]
    fn transfer_key_kinds_match_the_shared_kind_bytes() {
        use crate::class_layout::ClassId;
        use crate::inline_value::InlineValueType;
        for (key, kind) in [
            (
                InlineValueType::WriteTransferKey(ClassId(7)),
                super::TRANSFER_KIND_WRITE,
            ),
            (
                InlineValueType::ReadTransferKey(ClassId(7)),
                super::TRANSFER_KIND_READ,
            ),
            (
                InlineValueType::WatchKey(ClassId(7)),
                super::TRANSFER_KIND_WATCH,
            ),
        ] {
            assert_eq!(key.transfer_entry_kind(), Some(kind));
            assert_eq!(key.storage_bytes(), 16);
        }
        // Each kind fills exactly one completion case.
        let mut cases = super::TRANSFER_COMPLETION_CASES.map(|(_, case)| case);
        cases.sort_unstable();
        assert_eq!(cases, [0, 1, 2]);
        let mut kinds = super::TRANSFER_COMPLETION_CASES.map(|(kind, _)| kind);
        kinds.sort_unstable();
        assert_eq!(kinds, [0, 1, 2]);
        // A watch source is one word; only its bits reach the runtime.
        assert_eq!(InlineValueType::WatchSource(ClassId(7)).storage_bytes(), 8);
        assert!(InlineValueType::WatchSource(ClassId(7)).is_word());
    }

    #[test]
    fn transfer_control_scratch_matches_runtime_layout() {
        extern "C" {
            fn dr_v1_transfer_outcome_layout(size: *mut usize, align: *mut usize);
        }
        let (mut size, mut align) = (0, 0);
        // The runtime writes only these two disjoint scalar output slots.
        unsafe { dr_v1_transfer_outcome_layout(&mut size, &mut align) };
        assert_eq!(
            size,
            super::transfer_control_size(std::mem::size_of::<usize>() as u32) as usize
        );
        assert_eq!(align, 8);
    }

    #[test]
    fn borrowed_collection_slots_only_accept_readonly_accesses() {
        use crate::mir::NullableCollectionAccess as Access;
        for (access, code) in [
            (Access::Get, 0),
            (Access::First, 2),
            (Access::Last, 3),
            (Access::At, 7),
            (Access::Index, 9),
        ] {
            assert_eq!(super::collection_borrow_access_code(access), Some(code));
        }
        for access in [
            Access::Remove,
            Access::Pop,
            Access::PopFront,
            Access::PopBack,
            Access::RemoveAt,
        ] {
            assert_eq!(super::collection_borrow_access_code(access), None);
        }
    }

    #[test]
    fn every_interface_specialization_uses_a_paired_carrier() {
        assert_eq!(doria_rt::DR_INTERFACE_CARRIER_SIZE, size_of::<usize>() * 2);
        assert_eq!(
            doria_rt::DR_INTERFACE_VTABLE_HEADER_SIZE,
            size_of::<usize>() * super::INTERFACE_VTABLE_HEADER_WORDS
        );
        assert_eq!(super::INTERFACE_VTABLE_CLASS_DESCRIPTOR_WORD, 8);
        assert_eq!(super::INTERFACE_VTABLE_IO_TRANSFERRED_COUNT_WORD, 10);
        assert_eq!(super::INTERFACE_VTABLE_IO_PROGRESS_MAGIC_WORD, 11);
        for interface in [
            InterfaceTypeId::ERROR,
            InterfaceTypeId(1),
            InterfaceTypeId(42),
        ] {
            for pointer_width in [4, 8] {
                for ty in [
                    Type::Interface(interface),
                    Type::NullableInterface(interface),
                ] {
                    assert_eq!(
                        collection_value_width(ty, pointer_width),
                        Some(pointer_width * 2)
                    );
                    assert!(ty.has_move_ownership());
                }
            }
            assert_eq!(
                nullable_payload_type(Type::NullableInterface(interface)),
                Some(Type::Interface(interface))
            );
        }
    }

    #[test]
    fn collection_cleanup_scratch_matches_the_runtime_header() {
        assert_eq!(
            collection_header_size(size_of::<usize>() as u32) as usize,
            doria_rt::DR_COLLECTION_SIZE
        );
        assert_eq!(align_of::<usize>(), doria_rt::DR_COLLECTION_ALIGN);
    }

    #[test]
    fn only_a_windows_library_over_the_shared_runtime_uses_import_slots() {
        use super::RuntimeDataAccess::{Direct, ImportSlot};
        for (triple, shared, access) in [
            ("x86_64-pc-windows-msvc", true, ImportSlot),
            ("aarch64-pc-windows-msvc", true, ImportSlot),
            ("x86_64-pc-windows-msvc", false, Direct),
            ("x86_64-unknown-linux-gnu", true, Direct),
            ("aarch64-apple-darwin", true, Direct),
        ] {
            assert_eq!(
                super::RuntimeDataAccess::for_object(triple, shared),
                access,
                "{triple}, shared runtime: {shared}"
            );
        }
        assert_eq!(ImportSlot.symbol("dr_v1_x"), "__imp_dr_v1_x");
        assert_eq!(Direct.symbol("dr_v1_x"), "dr_v1_x");
    }

    #[test]
    fn only_windows_objects_mark_their_exports_with_directives() {
        use super::SymbolExport::{Directive, Global};
        for (triple, export) in [
            ("x86_64-pc-windows-msvc", Directive { gnu: false }),
            ("aarch64-pc-windows-msvc", Directive { gnu: false }),
            ("x86_64-pc-windows-gnu", Directive { gnu: true }),
            ("x86_64-pc-windows-gnullvm", Directive { gnu: true }),
            ("x86_64-unknown-linux-gnu", Global),
            ("aarch64-apple-darwin", Global),
        ] {
            assert_eq!(super::SymbolExport::for_object(triple), export, "{triple}");
        }
    }
}
