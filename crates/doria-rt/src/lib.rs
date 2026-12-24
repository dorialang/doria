#![cfg_attr(all(not(test), panic = "abort"), no_std)]

// Linked runtime artifacts always use panic=abort; unwind-mode builds exist only for check/test metadata.

use core::ffi::c_void;
use core::mem;
use core::ptr;
use doria_diagnostic_catalogue::source_excerpt::{self, SourceExcerpt};
use unicode_width::UnicodeWidthStr;

mod byte_io;
mod byte_region;
mod bytes;
mod c_entry;
mod cancellation;
mod cancellation_signal;
mod checked_io;
mod collection;
mod deadline;
mod device_io;
mod entry_args;
mod file_io;
mod foreign_handle;
mod foreign_string;
#[cfg(feature = "hosted-shared-runtime")]
mod identity;
#[cfg(test)]
mod io_cost_probe;
mod io_status;
#[cfg(feature = "hosted-shared-runtime")]
mod library_loading;
mod line_io;
mod mixed;
mod monotonic_clock;
mod native_handle;
mod owned_interface;
mod platform_io;
mod process;
mod region;
mod string_ops;
mod system_code;
pub mod terminal;
#[cfg(test)]
mod test_callback;
#[cfg(test)]
mod test_report;
mod transfer_group;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix_readiness;
mod utf8_stream;
mod variadic_call;
mod wait_budget;
#[cfg(any(windows, test))]
mod win32;

use device_io::{StandardStream, WriteOutcome};

const PANIC_STATUS: i32 = 101;

#[cfg(all(not(test), panic = "abort"))]
struct RuntimeAllocator;

#[cfg(all(not(test), panic = "abort"))]
unsafe impl core::alloc::GlobalAlloc for RuntimeAllocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        let header = mem::size_of::<*mut u8>();
        let Some(byte_length) = layout
            .size()
            .checked_add(layout.align() - 1)
            .and_then(|length| length.checked_add(header))
        else {
            return ptr::null_mut();
        };
        let allocation = allocate(byte_length);
        if allocation.is_null() {
            return allocation;
        }
        let start = allocation.add(header);
        let aligned = start
            .add(layout.align() - 1)
            .map_addr(|address| address & !(layout.align() - 1));
        aligned.sub(header).cast::<*mut u8>().write(allocation);
        aligned
    }

    unsafe fn dealloc(&self, memory: *mut u8, _layout: core::alloc::Layout) {
        let allocation = memory
            .sub(mem::size_of::<*mut u8>())
            .cast::<*mut u8>()
            .read();
        deallocate(allocation);
    }

    unsafe fn realloc(
        &self,
        memory: *mut u8,
        layout: core::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        let Ok(new_layout) = core::alloc::Layout::from_size_align(new_size, layout.align()) else {
            return ptr::null_mut();
        };
        let replacement = self.alloc(new_layout);
        if !replacement.is_null() {
            ptr::copy_nonoverlapping(memory, replacement, layout.size().min(new_size));
            self.dealloc(memory, layout);
        }
        replacement
    }
}

#[cfg(all(not(test), panic = "abort"))]
#[global_allocator]
static RUNTIME_ALLOCATOR: RuntimeAllocator = RuntimeAllocator;

/// What a diagnostic frame says about its function. One static record serves
/// every call.
#[repr(C)]
pub struct DrCallableV1 {
    pub function_name: *const u8,
    pub function_name_length: usize,
    pub source_path: *const u8,
    pub source_path_length: usize,
    pub source_text: *const u8,
    pub source_text_length: usize,
    pub function_span_start: usize,
    /// The spans that the active words of this function's frames number, or
    /// null when an active word is a span itself. See [`Activation`].
    pub active_sites: *const u64,
}

// SAFETY: the record is never written, and its pointers name static data.
unsafe impl Sync for DrCallableV1 {}

#[repr(C)]
pub struct DrStackFrameV3 {
    pub parent: *const DrStackFrameV3,
    pub callable: *const DrCallableV1,
    /// The active span, relative to the start of the function's span. A
    /// function's code therefore does not change when the function moves.
    /// A function with [`DrCallableV1::active_sites`] keeps site numbers here.
    pub active_start: u32,
    pub active_end: u32,
}

impl DrStackFrameV3 {
    /// # Safety
    ///
    /// `self.callable` points to a valid record.
    unsafe fn callable(&self) -> &DrCallableV1 {
        &*self.callable
    }

    /// # Safety
    ///
    /// `self.callable` points to a valid record.
    pub unsafe fn active_span_start(&self) -> usize {
        Activation::innermost(self).span().0
    }

    /// # Safety
    ///
    /// `self.callable` points to a valid record.
    pub unsafe fn active_span_end(&self) -> usize {
        Activation::innermost(self).span().1
    }

    /// A frame without a caller. Its record lives until the test process ends.
    #[cfg(test)]
    pub(crate) fn for_test(
        name: &[u8],
        path: &[u8],
        source: &[u8],
        function: core::ops::Range<usize>,
        active: core::ops::Range<usize>,
    ) -> Self {
        Self {
            parent: ptr::null(),
            active_start: (active.start as u32).wrapping_sub(function.start as u32),
            active_end: (active.end as u32).wrapping_sub(function.start as u32),
            callable: std::boxed::Box::leak(std::boxed::Box::new(DrCallableV1 {
                function_name: name.as_ptr(),
                function_name_length: name.len(),
                source_path: path.as_ptr(),
                source_path_length: path.len(),
                source_text: source.as_ptr(),
                source_text_length: source.len(),
                function_span_start: function.start,
                active_sites: ptr::null(),
            })),
        }
    }
}

/// How many bits of an active word number one call's site.
pub const ACTIVE_SITE_BITS: u32 = 12;

/// One call on the call path.
///
/// A frame usually stands for one call. A function that calls itself can hold
/// a few of its own nested calls in one frame. Its active word then lists
/// their sites, innermost in the lowest [`ACTIVE_SITE_BITS`] bits, and each
/// site is a one-based index into the function's
/// [`DrCallableV1::active_sites`].
#[derive(Clone, Copy)]
struct Activation {
    frame: *const DrStackFrameV3,
    word: u64,
}

impl Activation {
    /// # Safety
    ///
    /// `frame` is null or points to a valid frame.
    unsafe fn innermost(frame: *const DrStackFrameV3) -> Self {
        let word = if frame.is_null() {
            0
        } else {
            u64::from((*frame).active_start) | u64::from((*frame).active_end) << 32
        };
        Self { frame, word }
    }

    fn is_none(&self) -> bool {
        self.frame.is_null()
    }

    /// The call that made this one.
    ///
    /// # Safety
    ///
    /// This call exists, and its frame's chain is valid.
    unsafe fn caller(self) -> Self {
        let outer = self.word >> ACTIVE_SITE_BITS;
        if self.callable().active_sites.is_null() || outer == 0 {
            Self::innermost((*self.frame).parent)
        } else {
            Self {
                word: outer,
                ..self
            }
        }
    }

    /// # Safety
    ///
    /// This call exists, and its frame's record is valid.
    unsafe fn callable(&self) -> &DrCallableV1 {
        (*self.frame).callable()
    }

    /// The active span in the source.
    ///
    /// # Safety
    ///
    /// This call exists, and its frame's record is valid.
    unsafe fn span(&self) -> (usize, usize) {
        let callable = self.callable();
        let relative = if callable.active_sites.is_null() {
            self.word
        } else {
            let site = self.word & ((1 << ACTIVE_SITE_BITS) - 1);
            *callable.active_sites.add(site as usize - 1)
        };
        let offset =
            |part: u64| (callable.function_span_start as u32).wrapping_add(part as u32) as usize;
        (offset(relative), offset(relative >> 32))
    }
}

#[repr(C)]
pub struct DrRuntimeFactV2 {
    pub name: *const u8,
    pub name_length: usize,
    /// 1 = signed, 2 = unsigned, 3 = boolean, 4 = static string.
    pub kind: usize,
    pub value: u64,
    pub value_length: usize,
}

const RUNTIME_FACT_SIGNED: usize = 1;
const RUNTIME_FACT_UNSIGNED: usize = 2;
const RUNTIME_FACT_STATIC_STRING: usize = 4;

/// Opaque shared-ownership control block.
///
/// The class payload is a headerless native class value. It is either an
/// allocation of its own, which `payload` names, or it was constructed for this
/// block and follows it at `DR_SHARED_PAYLOAD_OFFSET`, which a null `payload`
/// records. Weak references keep this block, and a payload stored in it, alive
/// after the payload is destroyed.
#[repr(C)]
pub struct DrSharedControlV1 {
    strong_references: usize,
    weak_references: usize,
    payload: *mut u8,
    payload_descriptor: *mut u8,
    /// Absent once the payload has been destroyed.
    drop_payload: Option<unsafe extern "C" fn(*const DrStackFrameV3, *mut u8)>,
}

/// Opaque writable shared-ownership control block.
///
/// Unlike the readonly family, every writable-family handle and access object
/// observes the access state stored in this single per-allocation block. Its
/// payload is stored as the readonly family's is, at
/// `DR_WRITABLE_SHARED_PAYLOAD_OFFSET`.
#[repr(C)]
pub struct DrWritableSharedControlV1 {
    strong_references: usize,
    weak_references: usize,
    readonly_accesses: usize,
    writable_access_active: bool,
    payload: *mut u8,
    payload_descriptor: *mut u8,
    /// Absent once the payload has been destroyed.
    drop_payload: Option<unsafe extern "C" fn(*const DrStackFrameV3, *mut u8)>,
}

pub const DR_SHARED_STRONG_OFFSET: usize = mem::offset_of!(DrSharedControlV1, strong_references);
pub const DR_SHARED_WEAK_OFFSET: usize = mem::offset_of!(DrSharedControlV1, weak_references);
pub const DR_SHARED_POINTER_OFFSET: usize = mem::offset_of!(DrSharedControlV1, payload);
pub const DR_SHARED_DESCRIPTOR_OFFSET: usize =
    mem::offset_of!(DrSharedControlV1, payload_descriptor);
pub const DR_SHARED_DROP_OFFSET: usize = mem::offset_of!(DrSharedControlV1, drop_payload);
pub const DR_SHARED_SIZE: usize = mem::size_of::<DrSharedControlV1>();
/// Where a payload constructed for its readonly control block begins.
pub const DR_SHARED_PAYLOAD_OFFSET: usize =
    DR_SHARED_SIZE.next_multiple_of(NATURAL_ALLOCATION_ALIGNMENT);
pub const DR_WRITABLE_SHARED_STRONG_OFFSET: usize =
    mem::offset_of!(DrWritableSharedControlV1, strong_references);
pub const DR_WRITABLE_SHARED_WEAK_OFFSET: usize =
    mem::offset_of!(DrWritableSharedControlV1, weak_references);
pub const DR_WRITABLE_SHARED_READONLY_ACCESSES_OFFSET: usize =
    mem::offset_of!(DrWritableSharedControlV1, readonly_accesses);
pub const DR_WRITABLE_SHARED_WRITABLE_ACCESS_OFFSET: usize =
    mem::offset_of!(DrWritableSharedControlV1, writable_access_active);
pub const DR_WRITABLE_SHARED_POINTER_OFFSET: usize =
    mem::offset_of!(DrWritableSharedControlV1, payload);
pub const DR_WRITABLE_SHARED_DESCRIPTOR_OFFSET: usize =
    mem::offset_of!(DrWritableSharedControlV1, payload_descriptor);
pub const DR_WRITABLE_SHARED_DROP_OFFSET: usize =
    mem::offset_of!(DrWritableSharedControlV1, drop_payload);
pub const DR_WRITABLE_SHARED_SIZE: usize = mem::size_of::<DrWritableSharedControlV1>();
/// Where a payload constructed for its writable control block begins.
pub const DR_WRITABLE_SHARED_PAYLOAD_OFFSET: usize =
    DR_WRITABLE_SHARED_SIZE.next_multiple_of(NATURAL_ALLOCATION_ALIGNMENT);

impl DrSharedControlV1 {
    /// # Safety
    ///
    /// `control` must point to a live control block.
    unsafe fn payload(control: *const Self) -> *mut u8 {
        stored_payload(control.cast(), (*control).payload, DR_SHARED_PAYLOAD_OFFSET)
    }
}

impl DrWritableSharedControlV1 {
    /// # Safety
    ///
    /// `control` must point to a live control block.
    unsafe fn payload(control: *const Self) -> *mut u8 {
        stored_payload(
            control.cast(),
            (*control).payload,
            DR_WRITABLE_SHARED_PAYLOAD_OFFSET,
        )
    }
}

unsafe fn stored_payload(control: *const u8, payload: *mut u8, offset: usize) -> *mut u8 {
    if payload.is_null() {
        control.add(offset).cast_mut()
    } else {
        payload
    }
}

/// Opaque outside doria-rt. Bytes immediately follow this header.
#[repr(C)]
pub struct DrStringV1 {
    references: usize,
    byte_length: usize,
}

pub use byte_region::{
    dr_v1_array_region_copy, dr_v1_array_region_view, dr_v1_byte_region_copy,
    dr_v1_byte_region_copy_within, dr_v1_writable_array_region, dr_v2_array_region,
    dr_v2_array_region_subregion, dr_v2_byte_region_get, dr_v2_byte_region_set,
    dr_v2_byte_region_subregion, dr_v2_bytes_region,
};
pub use bytes::{DrBytesV1, DR_BYTES_DATA_OFFSET, DR_BYTES_LENGTH_OFFSET};
pub use collection::{
    DrCollectionV1, DR_COLLECTION_AGGREGATE_OFFSET, DR_COLLECTION_ALIGN,
    DR_COLLECTION_CAPACITY_OFFSET, DR_COLLECTION_FIXED_OFFSET, DR_COLLECTION_HASH_FACTOR,
    DR_COLLECTION_HASH_SHIFT, DR_COLLECTION_HEAD_OFFSET, DR_COLLECTION_INDEX_KEYED_OFFSET,
    DR_COLLECTION_INDEX_KIND_OFFSET, DR_COLLECTION_INDEX_OFFSET, DR_COLLECTION_INDEX_SLOTS_OFFSET,
    DR_COLLECTION_KEYED_OFFSET, DR_COLLECTION_KEYS_OFFSET, DR_COLLECTION_KIND_OFFSET,
    DR_COLLECTION_LENGTH_OFFSET, DR_COLLECTION_SIZE, DR_COLLECTION_VALUES_OFFSET,
    DR_COLLECTION_VALUE_ALIGNMENT_OFFSET, DR_COLLECTION_VALUE_NULLABLE_OFFSET,
    DR_COLLECTION_VALUE_SIZE_OFFSET, DR_COLLECTION_VALUE_STRIDE_OFFSET,
    DR_COLLECTION_VALUE_WIDTH_OFFSET,
};
pub use deadline::{dr_v1_deadline_from_now, DrDeadlineV1};
pub use mixed::DrMixedV1;
pub use monotonic_clock::dr_v1_monotonic_clock;
// Present only in archives that link a C runtime; see system_code.rs.
#[cfg(not(all(
    windows,
    feature = "standalone-windows-support",
    not(test),
    panic = "abort"
)))]
pub use system_code::capture::dr_v1_capture_system_code;
pub use system_code::dr_v1_last_system_code;
pub use transfer_group::adapter::DrAdapterContextV1;
pub use transfer_group::source::ResolveSourceCallback;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub use variadic_call::dr_v1_variadic_call;
pub use wait_budget::{dr_v1_wait_budget_init_deadline, DrWaitBudgetV1};

/// # Safety
///
/// `source` must be readable for `length` bytes, or may be null when `length` is zero.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_bytes_copy(source: *const u8, length: usize) -> *mut DrBytesV1 {
    bytes::copy(source, length)
}

/// Allocates zero-initialized reusable byte storage.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain. The result
/// must be released exactly once with `dr_v1_bytes_free`.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_bytes_allocate(
    current_frame: *const DrStackFrameV3,
    length: i64,
) -> *mut DrBytesV1 {
    if length < 0 {
        panic_signed_fact(
            current_frame,
            b"P1303",
            doria_diagnostic_catalogue::BYTE_BUFFER_LENGTH_FACT.as_bytes(),
            length,
        );
    }
    let Ok(length) = usize::try_from(length) else {
        dr_v2_panic_code(current_frame, b"P1302".as_ptr(), 5, ptr::null(), 0);
    };
    bytes::zeroed(length)
}

/// # Safety
///
/// `value` must be null or a live, uniquely owned byte buffer and must not be used afterward.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_bytes_free(value: *mut DrBytesV1) {
    bytes::free(value)
}

/// # Safety
///
/// `value` must point to a live byte buffer.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_bytes_length(value: *const DrBytesV1) -> usize {
    bytes::length(value)
}

/// Returns a borrowed pointer to the first byte, or null for an empty buffer.
///
/// # Safety
/// `value` must point to a live byte buffer.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_bytes_data(value: *const DrBytesV1) -> *const u8 {
    bytes::data(value)
}

/// # Safety
///
/// `value` must point to a live byte buffer and `current_frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_bytes_get(
    current_frame: *const DrStackFrameV3,
    value: *const DrBytesV1,
    index: usize,
) -> u8 {
    bytes::get(current_frame, value, index)
}

/// # Safety
///
/// `value` must be a uniquely borrowed live byte buffer and `current_frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_bytes_set(
    current_frame: *const DrStackFrameV3,
    value: *mut DrBytesV1,
    index: usize,
    byte: u8,
) {
    bytes::set(current_frame, value, index, byte)
}

/// # Safety
///
/// `left` and `right` must point to live byte buffers.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_bytes_equal(left: *const DrBytesV1, right: *const DrBytesV1) -> u8 {
    u8::from(bytes::equal(left, right))
}

/// # Safety
///
/// `collection` must point to a live canonical `uint8[]` runtime collection.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_bytes_from_collection(
    collection: *const DrCollectionV1,
) -> *mut DrBytesV1 {
    let length = collection::length(collection);
    let data = allocate(length);
    if length != 0 && data.is_null() {
        panic_catalogued(ptr::null(), b"P1302");
    }
    for index in 0..length {
        *data.add(index) = collection::value_at(ptr::null(), collection, index) as u8;
    }
    bytes::from_owned(data, length)
}

/// # Safety
///
/// `value` must point to a live byte buffer.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_bytes_to_collection(value: *const DrBytesV1) -> *mut DrCollectionV1 {
    let length = bytes::length(value);
    let collection = collection::new(length, false, true, mem::size_of::<u8>() as u8);
    for index in 0..length {
        collection::set_at(
            ptr::null(),
            collection,
            index,
            u64::from(bytes::get(ptr::null(), value, index)),
        );
    }
    collection
}

/// Allocates collection storage for generated Doria code.
///
/// # Safety
///
/// `keyed` and `fixed` must be canonical boolean bytes, and `value_width` must
/// be 1, 2, 4, or 8. The returned pointer must be released exactly once with
/// `dr_v1_collection_free`.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_new(
    length: usize,
    keyed: u8,
    fixed: u8,
    value_width: u8,
) -> *mut DrCollectionV1 {
    collection::new(length, keyed != 0, fixed != 0, value_width)
}

/// Allocates a Stage 26 collection using the compatible tail extension of the
/// private collection header. `kind` and `comparator` are validated compiler
/// identities; call `dr_v2_collection_finalize` after bulk population.
///
/// # Safety
///
/// Arguments must describe one of the four Stage 26 collection kinds.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_new(
    length: usize,
    keyed: u8,
    value_width: u8,
    kind: u8,
    comparator: u8,
) -> *mut DrCollectionV1 {
    collection::new_stage26(length, keyed != 0, value_width, kind, comparator)
}

/// Allocates inline aggregate element storage. Values are initialized by
/// generated code through the address-based slot API; the runtime never
/// interprets their bytes.
///
/// # Safety
///
/// The size, alignment, kind, and key shape must come from validated MIR.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_new_aggregate(
    current_frame: *const DrStackFrameV3,
    length: usize,
    keyed: u8,
    fixed: u8,
    value_size: usize,
    value_alignment: usize,
    kind: u8,
    comparator: u8,
) -> *mut DrCollectionV1 {
    collection::new_aggregate(
        current_frame,
        length,
        keyed != 0,
        fixed != 0,
        value_size,
        value_alignment,
        kind,
        comparator,
    )
}

/// Completes bulk sorting, heapification, or deque initialization.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed Stage 26 collection.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_finalize(collection: *mut DrCollectionV1) {
    collection::finalize_stage26(collection)
}

/// Copies a compiler-validated Copy-only source into a Stage 26 collection.
/// Strings are retained once per destination slot; the source is unchanged.
///
/// # Safety
///
/// The source shape, type tags, widths, and destination kind must agree.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_from_copy(
    source: *const DrCollectionV1,
    kind: u8,
    comparator: u8,
    keyed: u8,
    value_width: u8,
    key_kind: u8,
    value_kind: u8,
) -> *mut DrCollectionV1 {
    collection::from_copy(
        source,
        kind,
        comparator,
        keyed != 0,
        value_width,
        key_kind,
        value_kind,
    )
}

/// Allocates a sequence containing `count` bitwise copies of `value`.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain, and `fixed`
/// must be a canonical boolean byte. The returned pointer must be released
/// exactly once with `dr_v1_collection_free`.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_fill_word(
    current_frame: *const DrStackFrameV3,
    value: u64,
    count: i64,
    fixed: u8,
    value_width: u8,
) -> *mut DrCollectionV1 {
    if count < 0 {
        panic_signed_fact(
            current_frame,
            b"P1311",
            doria_diagnostic_catalogue::COLLECTION_FILL_COUNT_FACT.as_bytes(),
            count,
        );
    }
    collection::fill_word(
        current_frame,
        value,
        count as usize,
        fixed != 0,
        value_width,
    )
}

/// Copies complete Copy storage, including nullable presence and wide payloads.
/// Generated typed glue retains each copied managed inline claim.
///
/// # Safety
///
/// `value` points to a readable Copy carrier of the stated size and alignment.
/// Boolean flags are canonical, and `current_frame` is null or a live frame.
#[no_mangle]
pub unsafe extern "C" fn dr_v6_collection_fill_value(
    current_frame: *const DrStackFrameV3,
    value: *const u8,
    count: i64,
    fixed: u8,
    value_size: usize,
    value_alignment: usize,
    aggregate: u8,
    nullable: u8,
) -> *mut DrCollectionV1 {
    if count < 0 {
        panic_signed_fact(
            current_frame,
            b"P1311",
            doria_diagnostic_catalogue::COLLECTION_FILL_COUNT_FACT.as_bytes(),
            count,
        );
    }
    collection::fill_value(
        current_frame,
        value,
        count as usize,
        fixed != 0,
        value_size,
        value_alignment,
        aggregate != 0,
        nullable != 0,
    )
}

/// Allocates a sequence whose live length begins at zero. Generated code
/// initializes owned elements in order; cleanup visits only the live prefix.
///
/// # Safety
///
/// `current_frame` is null or a live frame chain, `fixed` is a canonical bool,
/// and generated code must not append beyond the reserved fixed capacity.
#[no_mangle]
pub unsafe extern "C" fn dr_v6_collection_construction_capacity(
    current_frame: *const DrStackFrameV3,
    count: i64,
    fixed: u8,
    value_width: u8,
    value_alignment: u8,
    aggregate: u8,
    keyed: u8,
    kind: u8,
    comparator: u8,
) -> *mut DrCollectionV1 {
    if count < 0 {
        panic_signed_fact(
            current_frame,
            b"P1311",
            doria_diagnostic_catalogue::COLLECTION_FILL_COUNT_FACT.as_bytes(),
            count,
        );
    }
    collection::construction_capacity(
        current_frame,
        count as usize,
        fixed != 0,
        value_width,
        value_alignment,
        aggregate != 0,
        keyed != 0,
        kind,
        comparator,
    )
}

/// Publishes the key of the last initialized entry in an unfinished collection.
///
/// # Safety
/// `collection` must be live, keyed, unfinished, and have an initialized final value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dr_v5_collection_initialize_key(
    collection: *mut DrCollectionV1,
    key: u64,
) {
    collection::initialize_key(collection, key);
}

/// Finds a string among the keys or the values of an insertion-ordered
/// collection, and returns `u64::MAX` when it is not there.
///
/// # Safety
/// `collection` must be live and hold strings where `keyed` says to look, and
/// `string` must be a live doria-rt string.
#[no_mangle]
pub unsafe extern "C" fn dr_v7_collection_string_position(
    collection: *mut DrCollectionV1,
    string: u64,
    keyed: u8,
) -> u64 {
    collection::string_position(collection, string as *const DrStringV1, keyed != 0) as u64
}

/// Allocates a sequence containing `count` retained references to `value`.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain, `value` must
/// be null or a live Doria string, and `fixed` must be a canonical boolean
/// byte. Every retained slot is released when the collection is dropped.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_fill_string(
    current_frame: *const DrStackFrameV3,
    value: *mut DrStringV1,
    count: i64,
    fixed: u8,
) -> *mut DrCollectionV1 {
    if count < 0 {
        panic_signed_fact(
            current_frame,
            b"P1311",
            doria_diagnostic_catalogue::COLLECTION_FILL_COUNT_FACT.as_bytes(),
            count,
        );
    }
    collection::fill_string(current_frame, value, count as usize, fixed != 0)
}

/// # Safety
///
/// `collection` must be null or a live pointer returned by
/// `dr_v1_collection_new`, and it must not be used after this call.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_free(collection: *mut DrCollectionV1) {
    collection::free(collection)
}

/// Resets a growable collection after generated type-aware drop glue has
/// released all live keys and values. The collection allocation is retained.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live named collection. Every live
/// owned key and value must already have been released exactly once.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_reset_after_cleanup(collection: *mut DrCollectionV1) {
    collection::reset_after_cleanup(collection)
}

/// Detaches the current storage from a growable collection before generated
/// type-aware drop glue invokes any user destructors.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain and
/// `collection` must be a uniquely borrowed live growable collection. The
/// `detached` must point to writable, properly aligned stack scratch large
/// enough for `DrCollectionV1`, and that snapshot must be consumed exactly once by
/// `dr_v3_collection_finish_detached_cleanup`.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_collection_detach_for_cleanup(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    detached: *mut DrCollectionV1,
) {
    collection::detach_for_cleanup(current_frame, collection, detached)
}

/// Finishes type-aware cleanup without disturbing entries inserted by a
/// destructor after the collection was detached.
///
/// # Safety
///
/// `collection` must be the live collection passed to
/// `dr_v3_collection_detach_for_cleanup`; `detached` must be that call's
/// unconsumed stack snapshot after generated drop glue released every logical
/// entry. This function releases only detached backing storage, never the
/// caller-owned snapshot itself.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_collection_finish_detached_cleanup(
    collection: *mut DrCollectionV1,
    detached: *mut DrCollectionV1,
) {
    collection::finish_detached_cleanup(collection, detached)
}

/// # Safety
///
/// `collection` must point to a live collection allocation.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_length(collection: *const DrCollectionV1) -> usize {
    collection::length(collection)
}

/// Returns the address of a validated aggregate collection slot.
///
/// # Safety
///
/// `collection` must be a live aggregate collection. The access shape and key
/// representation must come from validated MIR, and `current_frame` must be
/// null or point to a live Doria stack frame.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_value_at(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index_or_key: u64,
    positional: u8,
    key_kind: u8,
) -> *mut u8 {
    collection::aggregate_value_at(
        current_frame,
        collection,
        index_or_key,
        positional != 0,
        key_kind,
    )
}

/// Returns an exact read-only collection element address, or null for a
/// missing optional entry. Stored null values retain their nonnull address.
///
/// # Safety
///
/// `collection` must be live and borrowed for the lifetime of the returned
/// address. Access/key representations must come from validated MIR; mutation
/// or destruction of the collection cannot overlap that loan. `current_frame`
/// must be null or a live Doria stack frame.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_borrow_slot(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    key: u64,
    key_kind: u8,
    access: u8,
    positional: u8,
) -> *mut u8 {
    collection::borrow_slot(
        current_frame,
        collection,
        key,
        key_kind,
        access,
        positional != 0,
    )
}

/// Appends an uninitialized aggregate slot and returns its address.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed, live, growable aggregate
/// collection. Generated code must initialize the complete slot before any
/// operation can observe it.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_push_slot(
    collection: *mut DrCollectionV1,
) -> *mut u8 {
    collection::aggregate_push_slot(collection)
}

/// Prepends an uninitialized aggregate slot and returns its address.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed, live aggregate deque. Generated
/// code must initialize the complete slot before any operation can observe it.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_push_front_slot(
    collection: *mut DrCollectionV1,
) -> *mut u8 {
    collection::aggregate_push_front_slot(collection)
}

/// Inserts an uninitialized aggregate slot and returns its address.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed, live, growable aggregate
/// collection, `index` must be a valid insertion position, and `current_frame`
/// must be null or point to a live Doria stack frame. Generated code must
/// initialize the complete slot before any operation can observe it.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_insert_slot(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index: usize,
) -> *mut u8 {
    collection::aggregate_insert_slot(current_frame, collection, index)
}

/// Removes an aggregate slot into caller-owned storage.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live aggregate collection,
/// `index` must be in bounds, and `destination` must be writable for the
/// collection's declared value size. `current_frame` must be null or live.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_remove_at_into(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index: usize,
    destination: *mut u8,
) {
    collection::aggregate_remove_at_into(current_frame, collection, index, destination)
}

/// Removes an endpoint aggregate slot into caller-owned storage when present.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live aggregate collection,
/// `found` must be writable for one byte, and `destination` must be writable
/// for the collection's declared value size.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_pop_into(
    collection: *mut DrCollectionV1,
    front: u8,
    found: *mut u8,
    destination: *mut u8,
) {
    collection::aggregate_pop_into(collection, front != 0, found, destination)
}

/// Finds or inserts a keyed aggregate slot and returns its address.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live keyed aggregate collection,
/// the key representation must match `key_kind`, and `replaced` must be
/// writable for one byte. The returned slot must be initialized before use.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_keyed_set_slot(
    collection: *mut DrCollectionV1,
    key: u64,
    key_kind: u8,
    replaced: *mut u8,
) -> *mut u8 {
    collection::aggregate_keyed_set_slot(collection, key, key_kind, replaced)
}

/// Removes a keyed aggregate slot into caller-owned storage when present.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live keyed aggregate collection;
/// the key representation must match `key_kind`; `found` and `removed_key`
/// must be writable; and `destination` must fit the declared value size.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_keyed_remove_into(
    collection: *mut DrCollectionV1,
    key: u64,
    key_kind: u8,
    found: *mut u8,
    removed_key: *mut u64,
    destination: *mut u8,
) {
    collection::aggregate_keyed_remove_into(
        collection,
        key,
        key_kind,
        found,
        removed_key,
        destination,
    )
}

/// Performs a validated nullable aggregate collection access.
///
/// # Safety
///
/// `collection` must be a live aggregate collection and uniquely borrowed for
/// mutating access codes. The key and access code must come from validated MIR;
/// `found` and `removed_key` must be writable; and `destination` must fit the
/// collection's declared value size.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_aggregate_nullable_access_into(
    collection: *mut DrCollectionV1,
    key: u64,
    key_kind: u8,
    access: u8,
    stored_nullable: u8,
    found: *mut u8,
    removed_key: *mut u64,
    destination: *mut u8,
) {
    collection::aggregate_nullable_access_into(
        collection,
        key,
        key_kind,
        access,
        stored_nullable != 0,
        found,
        removed_key,
        destination,
    )
}

/// # Safety
///
/// `collection` must be a uniquely borrowed live growable collection, and
/// `value` must use the element representation declared by generated MIR.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_push(collection: *mut DrCollectionV1, value: u64) {
    collection::push(collection, value)
}

/// Pushes a nullable value without allocating a per-element box.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live growable collection whose
/// element representation matches `value`.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_push_nullable(
    collection: *mut DrCollectionV1,
    present: u8,
    value: u64,
) {
    collection::push_nullable(collection, present != 0, value)
}

/// Pushes at the logical front of a Deque.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live Deque.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_push_front(collection: *mut DrCollectionV1, value: u64) {
    collection::push_front(collection, value)
}

/// Pushes a nullable value at the logical front of a Deque.
///
/// # Safety
///
/// `collection` must be a uniquely borrowed live Deque.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_push_front_nullable(
    collection: *mut DrCollectionV1,
    present: u8,
    value: u64,
) {
    collection::push_front_nullable(collection, present != 0, value)
}

/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain.
/// `collection` must be a uniquely borrowed live growable collection, and
/// `value` must use its element representation.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_insert_at(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index: usize,
    value: u64,
) {
    collection::insert_at(current_frame, collection, index, value)
}

/// Inserts a nullable element while preserving its presence bit.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain, and
/// `collection` must be a uniquely borrowed live growable collection.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_insert_at_nullable(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index: usize,
    present: u8,
    value: u64,
) {
    collection::insert_at_nullable(current_frame, collection, index, present != 0, value)
}

/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain, and
/// `collection` must be a uniquely borrowed live growable collection.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_remove_at(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index: usize,
) -> u64 {
    collection::remove_at(current_frame, collection, index)
}

/// # Safety
///
/// `collection` must be a uniquely borrowed live growable collection and
/// `found` must point to writable storage for one byte.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_pop(
    collection: *mut DrCollectionV1,
    found: *mut u8,
) -> u64 {
    collection::pop(collection, found)
}

/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain, and
/// `collection` must point to a live collection allocation.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_value_at(
    current_frame: *const DrStackFrameV3,
    collection: *const DrCollectionV1,
    index: usize,
) -> u64 {
    collection::value_at(current_frame, collection, index)
}

/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain, and
/// `collection` must point to a live keyed collection allocation.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_key_at(
    current_frame: *const DrStackFrameV3,
    collection: *const DrCollectionV1,
    index: usize,
) -> u64 {
    collection::key_at(current_frame, collection, index)
}

/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain.
/// `collection` must be a uniquely borrowed live collection, and `value` must
/// use its element representation.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_set_at(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index: usize,
    value: u64,
) -> u64 {
    collection::set_at(current_frame, collection, index, value)
}

/// Replaces a nullable element and reports whether the previous payload existed.
///
/// # Safety
///
/// All pointers must be valid for the documented operation.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_set_at_nullable(
    current_frame: *const DrStackFrameV3,
    collection: *mut DrCollectionV1,
    index: usize,
    present: u8,
    value: u64,
    previous_present: *mut u8,
) -> u64 {
    collection::set_at_nullable(
        current_frame,
        collection,
        index,
        present != 0,
        value,
        previous_present,
    )
}

/// # Safety
///
/// `collection` must point to a live keyed collection. `key` must match
/// `key_kind`, and `found` must point to writable storage for one byte.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_keyed_get(
    collection: *const DrCollectionV1,
    key: u64,
    key_kind: u8,
    found: *mut u8,
) -> u64 {
    collection::keyed_get(collection, key, key_kind, found)
}

/// Reads a keyed nullable value while reporting key existence separately from
/// the stored value's presence bit.
///
/// # Safety
///
/// `collection` must point to a live keyed collection. `key` must match
/// `key_kind`; `found` and `present` must each point to writable one-byte storage.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_keyed_get_nullable(
    collection: *const DrCollectionV1,
    key: u64,
    key_kind: u8,
    found: *mut u8,
    present: *mut u8,
) -> u64 {
    collection::keyed_get_nullable(collection, key, key_kind, found, present)
}

/// # Safety
///
/// `collection` must be a uniquely borrowed live keyed collection. `key` and
/// `value` must match its declared representations, and `replaced` must point
/// to writable storage for one byte.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_keyed_set(
    collection: *mut DrCollectionV1,
    key: u64,
    value: u64,
    key_kind: u8,
    replaced: *mut u8,
) -> u64 {
    collection::keyed_set(collection, key, value, key_kind, replaced)
}

/// Sets a nullable mapped value and reports both key replacement and the
/// replaced value's presence bit.
///
/// # Safety
///
/// All pointers must be valid for the documented operation.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_keyed_set_nullable(
    collection: *mut DrCollectionV1,
    key: u64,
    value: u64,
    present: u8,
    key_kind: u8,
    replaced: *mut u8,
    previous_present: *mut u8,
) -> u64 {
    collection::keyed_set_nullable(
        collection,
        key,
        value,
        present != 0,
        key_kind,
        replaced,
        previous_present,
    )
}

/// # Safety
///
/// `collection` must point to a live keyed collection and `key` must match
/// `key_kind`.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_keyed_has(
    collection: *const DrCollectionV1,
    key: u64,
    key_kind: u8,
) -> u8 {
    u8::from(collection::keyed_has(collection, key, key_kind))
}

/// # Safety
///
/// `collection` must be a uniquely borrowed live keyed collection. `key` must
/// match `key_kind`; `found` and `removed_key` must point to writable storage.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_keyed_remove(
    collection: *mut DrCollectionV1,
    key: u64,
    key_kind: u8,
    found: *mut u8,
    removed_key: *mut u64,
) -> u64 {
    collection::keyed_remove(collection, key, key_kind, found, removed_key)
}

/// # Safety
///
/// `collection` must be a live collection, uniquely borrowed for mutating
/// access modes. `key` must match `key_kind`; `found` and `removed_key` must
/// point to writable storage.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_nullable_access(
    collection: *mut DrCollectionV1,
    key: u64,
    key_kind: u8,
    access: u8,
    found: *mut u8,
    removed_key: *mut u64,
) -> u64 {
    collection::nullable_access(collection, key, key_kind, access, found, removed_key)
}

/// # Safety
///
/// `collection` must point to a live collection and `value` must match
/// `value_kind`.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_contains(
    collection: *const DrCollectionV1,
    value: u64,
    present: u8,
    value_kind: u8,
) -> u8 {
    u8::from(collection::contains(
        collection,
        value,
        present != 0,
        value_kind,
    ))
}

/// # Safety
///
/// `collection` must point to a live unkeyed collection, `value` and `present`
/// must describe one value of its element type, and `found` must point to
/// writable storage.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_index_of(
    collection: *const DrCollectionV1,
    value: u64,
    present: u8,
    value_kind: u8,
    found: *mut u8,
) -> u64 {
    collection::index_of(collection, value, present != 0, value_kind, found)
}

/// # Safety
///
/// `payload` must use the representation implied by `tag` and `type_id`.
/// The returned box owns that payload until generated code explicitly drops it.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_new(tag: u8, type_id: u32, payload: u64) -> *mut DrMixedV1 {
    let value = mixed::new_owned(tag, type_id, payload);
    if value.is_null() {
        panic_catalogued(ptr::null(), b"P1320");
    }
    value
}

/// # Safety
///
/// `payload` must remain live for the returned shell's lifetime.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_new_borrowed(
    tag: u8,
    type_id: u32,
    payload: u64,
) -> *mut DrMixedV1 {
    let value = mixed::new_borrowed(tag, type_id, payload);
    if value.is_null() {
        panic_catalogued(ptr::null(), b"P1320");
    }
    value
}

/// Copies one compiler-laid-out aggregate into the existing mixed owner allocation.
///
/// # Safety
///
/// `source` must point to `byte_length` readable bytes whose alignment is described by
/// `alignment`. Generated code remains responsible for the payload's type-aware drop.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_mixed_new_aggregate(
    tag: u8,
    type_id: u32,
    source: *const u8,
    byte_length: usize,
    alignment: usize,
) -> *mut DrMixedV1 {
    let value = mixed::new_owned_aggregate(tag, type_id, source, byte_length, alignment);
    if value.is_null() {
        panic_catalogued(ptr::null(), b"P1320");
    }
    value
}

/// Copies one borrowed compiler-laid-out aggregate into a mixed shell.
///
/// # Safety
///
/// `source` must point to `byte_length` readable bytes whose alignment is described by
/// `alignment`. The aggregate's referenced payload must outlive the returned shell.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_mixed_new_aggregate_borrowed(
    tag: u8,
    type_id: u32,
    source: *const u8,
    byte_length: usize,
    alignment: usize,
) -> *mut DrMixedV1 {
    let value = mixed::new_borrowed_aggregate(tag, type_id, source, byte_length, alignment);
    if value.is_null() {
        panic_catalogued(ptr::null(), b"P1320");
    }
    value
}

/// # Safety
///
/// `value` must point to a live mixed box.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_clone_owned(value: *const DrMixedV1) -> *mut DrMixedV1 {
    let clone = mixed::clone_owned(value);
    if clone.is_null() {
        panic_catalogued(ptr::null(), b"P1322");
    }
    clone
}

/// Returns whether this released the final claim to an owned payload.
///
/// # Safety
///
/// `value` must point to a live mixed box.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_release_owned(value: *mut DrMixedV1) -> u8 {
    u8::from(mixed::release_owned(value))
}

/// # Safety
///
/// `value` must be null or a live box returned by `dr_v1_mixed_new`.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_free(value: *mut DrMixedV1) {
    mixed::free(value)
}

/// # Safety
///
/// `value` must be null or point to a live mixed box.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_tag(value: *const DrMixedV1) -> u8 {
    value.as_ref().map_or(0, |value| value.tag)
}

/// # Safety
///
/// `value` must be null or point to a live mixed box.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_type_id(value: *const DrMixedV1) -> u32 {
    value.as_ref().map_or(0, |value| value.type_id)
}

/// # Safety
///
/// `value` must be null or point to a live mixed box.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_mixed_payload(value: *const DrMixedV1) -> u64 {
    value.as_ref().map_or(0, |value| value.payload)
}

/// # Safety
///
/// `collection` must be a uniquely borrowed live Set and `value` must match
/// `value_kind`.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_push_unique(
    collection: *mut DrCollectionV1,
    value: u64,
    present: u8,
    value_kind: u8,
) -> u8 {
    u8::from(collection::push_unique(
        collection,
        value,
        present != 0,
        value_kind,
    ))
}

/// # Safety
///
/// `collection` must be a uniquely borrowed live Set, `value` must match
/// `value_kind`, and `removed` must point to writable storage.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_collection_remove_value(
    collection: *mut DrCollectionV1,
    value: u64,
    present: u8,
    value_kind: u8,
    removed: *mut u64,
    removed_present: *mut u8,
) -> u8 {
    u8::from(collection::remove_value(
        collection,
        value,
        present != 0,
        value_kind,
        removed,
        removed_present,
    ))
}

/// # Safety
///
/// `left` and `right` must point to live Sets with the same element
/// representation, and `value_kind` must describe that representation. The
/// returned collection must be released exactly once.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_collection_set_algebra(
    left: *const DrCollectionV1,
    right: *const DrCollectionV1,
    operation: u8,
    value_kind: u8,
) -> *mut DrCollectionV1 {
    collection::set_algebra(left, right, operation, value_kind)
}

const STRING_HEADER_SIZE: usize = mem::size_of::<DrStringV1>();
const IMMORTAL_STRING_REFERENCES: usize = usize::MAX;

pub type DrMainIntV2 = unsafe extern "C" fn(*const DrStackFrameV3) -> i64;
pub type DrMainVoidV2 = unsafe extern "C" fn(*const DrStackFrameV3);

/// Entry forms that take the program arguments (decision 0099). The list is
/// owned by the glue and borrowed by `main`, so the callee never releases it.
pub type DrMainIntArgsV2 =
    unsafe extern "C" fn(*const DrStackFrameV3, *const usize, *mut DrCollectionV1) -> i64;
pub type DrMainVoidArgsV2 =
    unsafe extern "C" fn(*const DrStackFrameV3, *const usize, *mut DrCollectionV1);

#[repr(C)]
pub struct DrInterfaceCarrierV1 {
    object: *mut u8,
    vtable: *const DrInterfaceVtableV1,
}

#[repr(C)]
struct DrInterfaceVtableV1 {
    type_name: *const u8,
    type_name_length: usize,
    message_offset: usize,
    drop: unsafe extern "C" fn(*const DrStackFrameV3, *mut u8),
    class_size: usize,
    origin_offset: usize,
    assertion_offsets: usize,
    assertion_magic: usize,
    class_descriptor: *const u8,
    interface_id: usize,
    io_transferred_byte_count_offset: usize,
    io_progress_magic: usize,
}

pub const DR_INTERFACE_CARRIER_SIZE: usize = mem::size_of::<DrInterfaceCarrierV1>();
pub const DR_INTERFACE_VTABLE_HEADER_SIZE: usize = mem::size_of::<DrInterfaceVtableV1>();

const ASSERTION_ERROR_DESCRIPTOR_MAGIC: usize = 0xA557_0004;
const IO_ERROR_PROGRESS_DESCRIPTOR_MAGIC: usize = 0x10E0_0005;
const IO_ERROR_TYPE: &[u8] = b"Doria\\Std\\Io\\IoError";
const ASSERTION_ERROR_TYPE: &[u8] = b"Doria\\Std\\Test\\AssertionError";
const ASSERTION_FACT_COUNT: usize = 12;

struct AssertionFactsV4 {
    matcher: *const DrStringV1,
    negated: bool,
    actual_present: bool,
    actual_type: *const DrStringV1,
    actual_presentation: *const DrStringV1,
    expected_present: bool,
    expected_type: *const DrStringV1,
    expected_presentation: *const DrStringV1,
    difference_present: bool,
    difference: *const DrStringV1,
    user_message_present: bool,
    user_message: *const DrStringV1,
}

#[repr(C)]
struct DrErrorOriginV1 {
    source_path: *const u8,
    source_path_length: usize,
    source_text: *const u8,
    source_text_length: usize,
    span_start: usize,
    span_end: usize,
    function_name: *const u8,
    function_name_length: usize,
}

pub type DrMainCheckedIntV3 =
    unsafe extern "C" fn(*const DrStackFrameV3, *mut i64, *mut DrInterfaceCarrierV1) -> u8;
pub type DrMainCheckedVoidV3 =
    unsafe extern "C" fn(*const DrStackFrameV3, *mut DrInterfaceCarrierV1) -> u8;
pub type DrMainCheckedIntArgsV3 = unsafe extern "C" fn(
    *const DrStackFrameV3,
    *mut i64,
    *mut DrInterfaceCarrierV1,
    *const usize,
    *mut DrCollectionV1,
) -> u8;
pub type DrMainCheckedVoidArgsV3 = unsafe extern "C" fn(
    *const DrStackFrameV3,
    *mut DrInterfaceCarrierV1,
    *const usize,
    *mut DrCollectionV1,
) -> u8;

/// Validates process arguments for an entrypoint that does not request the list.
///
/// # Safety
///
/// `argv` must be the argument vector the process was started with, valid for
/// `argc` entries.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_validate_entry_args(argc: i32, argv: *const *const u8) {
    entry_args::validate(argc, argv);
}

/// Allocates a headerless native class payload.
///
/// This is a private, versioned compiler/runtime ABI. `byte_alignment` is
/// bounded by the platform allocator's natural alignment, including wide inline
/// values. Empty classes receive a unique,
/// freeable one-byte allocation. Allocation failure panics with status 101.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain. The returned
/// pointer must be released exactly once with `dr_v1_class_free`.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_class_allocate(
    current_frame: *const DrStackFrameV3,
    byte_length: usize,
    byte_alignment: usize,
) -> *mut u8 {
    if byte_alignment == 0
        || !byte_alignment.is_power_of_two()
        || byte_alignment > NATURAL_ALLOCATION_ALIGNMENT
    {
        panic_catalogued(current_frame, b"P1601");
    }
    let payload = allocate(byte_length.max(1));
    if payload.is_null() {
        panic_catalogued(current_frame, b"P1601");
    }
    // Stage 19 constructors may initialize a proven subset of fields in their
    // body. Zeroing the private payload keeps replacement-style stores safe
    // before those slots acquire their first owned value; no zeroed slot is
    // observable as a Doria value before construction completes.
    ptr::write_bytes(payload, 0, byte_length.max(1));
    payload
}

/// Frees a payload returned by `dr_v2_class_allocate`.
///
/// # Safety
///
/// `payload` must be null or a live class payload allocated by the matching
/// runtime. A live payload may be passed exactly once.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_class_free(payload: *mut u8) {
    if !payload.is_null() {
        deallocate(payload);
    }
}

/// Allocates zeroed, aligned storage for one escaping closure environment.
///
/// The word immediately before the returned address is compiler-private
/// allocator bookkeeping. Generated closure drop glue must release the address
/// exactly once with `dr_v1_closure_environment_free`.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain. `byte_alignment`
/// must be a nonzero power of two.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_closure_environment_allocate(
    current_frame: *const DrStackFrameV3,
    byte_length: usize,
    byte_alignment: usize,
) -> *mut u8 {
    if byte_alignment == 0 || !byte_alignment.is_power_of_two() {
        panic_catalogued(current_frame, b"P1206");
    }
    let header = mem::size_of::<*mut u8>();
    let Some(allocation_size) = byte_length
        .max(1)
        .checked_add(byte_alignment - 1)
        .and_then(|size| size.checked_add(header))
    else {
        panic_catalogued(current_frame, b"P1206");
    };
    let allocation = allocate(allocation_size);
    if allocation.is_null() {
        panic_catalogued(current_frame, b"P1206");
    }
    let start = allocation.add(header);
    let environment = start
        .add(byte_alignment - 1)
        .map_addr(|address| address & !(byte_alignment - 1));
    environment.sub(header).cast::<*mut u8>().write(allocation);
    ptr::write_bytes(environment, 0, byte_length.max(1));
    environment
}

/// Releases storage returned by `dr_v1_closure_environment_allocate`.
///
/// # Safety
///
/// `environment` must be null or a live environment address returned by the
/// matching allocator. A live address may be passed exactly once.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_closure_environment_free(environment: *mut u8) {
    if environment.is_null() {
        return;
    }
    let header = mem::size_of::<*mut u8>();
    let allocation = environment.sub(header).cast::<*mut u8>().read();
    deallocate(allocation);
}

/// Allocates a shared control block of either family for generated code, which
/// initializes it.
///
/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain. The returned
/// address must be released exactly once, by `dr_v1_shared_free` or by the
/// runtime release of the last reference to an initialized block.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_shared_allocate(
    current_frame: *const DrStackFrameV3,
    byte_length: usize,
) -> *mut u8 {
    let control = allocate(byte_length);
    if control.is_null() {
        panic_catalogued(current_frame, b"P1502");
    }
    control
}

/// Frees a shared control block without inspecting it.
///
/// # Safety
///
/// `control` must be a live block that no handle refers to, and must not be
/// used afterward.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_shared_free(control: *mut u8) {
    deallocate(control);
}

/// Creates the first strong reference for an already-constructed class payload.
///
/// # Safety
///
/// `payload` must be a uniquely owned live class payload and `drop_payload` must
/// be its matching generated drop glue. Ownership transfers to the returned
/// control block.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_shared_create(
    current_frame: *const DrStackFrameV3,
    payload: *mut u8,
    drop_payload: unsafe extern "C" fn(*const DrStackFrameV3, *mut u8),
) -> *mut DrSharedControlV1 {
    dr_v3_shared_create(current_frame, payload, ptr::null_mut(), drop_payload)
}

/// Creates the first strong reference and preserves an optional dynamic-class
/// descriptor alongside the headerless payload.
///
/// # Safety
///
/// `payload` and `drop_payload` have the same requirements as
/// `dr_v2_shared_create`. A non-null `payload_descriptor` must remain static for
/// the lifetime of the process.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_shared_create(
    current_frame: *const DrStackFrameV3,
    payload: *mut u8,
    payload_descriptor: *mut u8,
    drop_payload: unsafe extern "C" fn(*const DrStackFrameV3, *mut u8),
) -> *mut DrSharedControlV1 {
    let control = dr_v1_shared_allocate(current_frame, mem::size_of::<DrSharedControlV1>())
        .cast::<DrSharedControlV1>();
    control.write(DrSharedControlV1 {
        strong_references: 1,
        weak_references: 0,
        payload,
        payload_descriptor,
        drop_payload: Some(drop_payload),
    });
    control
}

/// Creates one additional strong owner.
///
/// # Safety
///
/// `control` must point to a live control block with a live payload.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_shared_retain(
    current_frame: *const DrStackFrameV3,
    control: *mut DrSharedControlV1,
) -> *mut DrSharedControlV1 {
    let Some(next) = (*control).strong_references.checked_add(1) else {
        panic_catalogued(current_frame, b"P1503");
    };
    (*control).strong_references = next;
    control
}

/// Releases one strong owner and destroys the payload exactly once.
///
/// # Safety
///
/// `control` must be null or hold a live strong reference. The released handle
/// must not be used afterward.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_shared_release(
    current_frame: *const DrStackFrameV3,
    control: *mut DrSharedControlV1,
) {
    if control.is_null() {
        return;
    }
    debug_assert!((*control).strong_references != 0);
    (*control).strong_references -= 1;
    if (*control).strong_references != 0 {
        return;
    }
    // Destroying the payload can release the last weak reference. The drop
    // stays recorded until then, which keeps the control block alive.
    if let Some(drop_payload) = (*control).drop_payload {
        drop_payload(current_frame, DrSharedControlV1::payload(control));
    }
    (*control).drop_payload = None;
    if (*control).weak_references == 0 {
        deallocate(control.cast());
    }
}

/// Creates one weak reference without retaining the payload.
///
/// # Safety
///
/// `control` must point to a live control block with a strong reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_shared_create_weak(
    current_frame: *const DrStackFrameV3,
    control: *mut DrSharedControlV1,
) -> *mut DrSharedControlV1 {
    let Some(next) = (*control).weak_references.checked_add(1) else {
        panic_catalogued(current_frame, b"P1504");
    };
    (*control).weak_references = next;
    control
}

/// Releases one weak reference.
///
/// # Safety
///
/// `control` must hold a live weak reference. The released handle must not be
/// used afterward.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_shared_release_weak(control: *mut DrSharedControlV1) {
    debug_assert!(!control.is_null());
    debug_assert!((*control).weak_references != 0);
    (*control).weak_references -= 1;
    // A drop still recorded has an owner, or its release is under way and
    // frees the control block.
    if (*control).weak_references == 0 && (*control).drop_payload.is_none() {
        deallocate(control.cast());
    }
}

/// Attempts to create a strong owner from a weak reference.
///
/// # Safety
///
/// `control` must hold a live weak reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_shared_acquire(
    current_frame: *const DrStackFrameV3,
    control: *mut DrSharedControlV1,
) -> *mut DrSharedControlV1 {
    if (*control).strong_references == 0 {
        return ptr::null_mut();
    }
    dr_v2_shared_retain(current_frame, control)
}

/// Returns the live class payload behind a strong reference.
///
/// # Safety
///
/// `control` must point to a live control block with a strong reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_shared_payload(control: *const DrSharedControlV1) -> *mut u8 {
    debug_assert!(!control.is_null());
    debug_assert!((*control).strong_references != 0);
    debug_assert!((*control).drop_payload.is_some());
    DrSharedControlV1::payload(control)
}

/// Returns the optional dynamic-class descriptor stored with a shared payload.
///
/// # Safety
///
/// `control` must point to a live control block with a strong reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_shared_payload_descriptor(
    control: *const DrSharedControlV1,
) -> *mut u8 {
    debug_assert!(!control.is_null());
    debug_assert!((*control).strong_references != 0);
    (*control).payload_descriptor
}

/// Creates the first writable-family strong reference for an owned payload.
///
/// # Safety
///
/// `payload` must be uniquely owned and live, and `drop_payload` must match it.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_create(
    current_frame: *const DrStackFrameV3,
    payload: *mut u8,
    drop_payload: unsafe extern "C" fn(*const DrStackFrameV3, *mut u8),
) -> *mut DrWritableSharedControlV1 {
    dr_v3_writable_shared_create(current_frame, payload, ptr::null_mut(), drop_payload)
}

/// Creates the first writable-family strong reference while preserving an
/// optional dynamic-class descriptor.
///
/// # Safety
///
/// `payload` and `drop_payload` have the same requirements as
/// `dr_v2_writable_shared_create`. A non-null `payload_descriptor` must remain
/// static for the lifetime of the process.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_writable_shared_create(
    current_frame: *const DrStackFrameV3,
    payload: *mut u8,
    payload_descriptor: *mut u8,
    drop_payload: unsafe extern "C" fn(*const DrStackFrameV3, *mut u8),
) -> *mut DrWritableSharedControlV1 {
    let control = dr_v1_shared_allocate(current_frame, mem::size_of::<DrWritableSharedControlV1>())
        .cast::<DrWritableSharedControlV1>();
    control.write(DrWritableSharedControlV1 {
        strong_references: 1,
        weak_references: 0,
        readonly_accesses: 0,
        writable_access_active: false,
        payload,
        payload_descriptor,
        drop_payload: Some(drop_payload),
    });
    control
}

/// Creates one additional writable-family strong owner.
///
/// # Safety
///
/// `control` must point to a live writable control block with a live payload.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_retain(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) -> *mut DrWritableSharedControlV1 {
    let Some(next) = (*control).strong_references.checked_add(1) else {
        panic_catalogued(current_frame, b"P1503");
    };
    (*control).strong_references = next;
    control
}

/// Releases one writable-family strong owner.
///
/// # Safety
///
/// `control` must be null or hold a live strong reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_release(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) {
    if control.is_null() {
        return;
    }
    debug_assert!((*control).strong_references != 0);
    (*control).strong_references -= 1;
    if (*control).strong_references != 0 {
        return;
    }
    debug_assert_eq!((*control).readonly_accesses, 0);
    debug_assert!(!(*control).writable_access_active);
    // Destroying the payload can release the last weak reference. The drop
    // stays recorded until then, which keeps the control block alive.
    if let Some(drop_payload) = (*control).drop_payload {
        drop_payload(current_frame, DrWritableSharedControlV1::payload(control));
    }
    (*control).drop_payload = None;
    if (*control).weak_references == 0 {
        deallocate(control.cast());
    }
}

/// Creates one writable-family weak reference.
///
/// # Safety
///
/// `control` must point to a live writable control block with a strong owner.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_create_weak(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) -> *mut DrWritableSharedControlV1 {
    let Some(next) = (*control).weak_references.checked_add(1) else {
        panic_catalogued(current_frame, b"P1504");
    };
    (*control).weak_references = next;
    control
}

/// Releases one writable-family weak reference.
///
/// # Safety
///
/// `control` must hold a live weak reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_writable_shared_release_weak(
    control: *mut DrWritableSharedControlV1,
) {
    debug_assert!(!control.is_null());
    debug_assert!((*control).weak_references != 0);
    (*control).weak_references -= 1;
    // A drop still recorded has an owner, or its release is under way and
    // frees the control block.
    if (*control).weak_references == 0 && (*control).drop_payload.is_none() {
        deallocate(control.cast());
    }
}

/// Attempts to create a writable-family strong owner from a weak reference.
///
/// # Safety
///
/// `control` must hold a live writable-family weak reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_acquire(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) -> *mut DrWritableSharedControlV1 {
    if (*control).strong_references == 0 {
        return ptr::null_mut();
    }
    dr_v2_writable_shared_retain(current_frame, control)
}

/// Acquires one readonly access object and its strong ownership claim.
///
/// # Safety
///
/// `control` must point to a live writable control block.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_acquire_readonly_access(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) -> *mut DrWritableSharedControlV1 {
    if (*control).writable_access_active {
        panic_shared_access_conflict(
            current_frame,
            doria_diagnostic_catalogue::WRITABLE_THEN_READONLY_CONFLICT,
        );
    }
    let Some(next_accesses) = (*control).readonly_accesses.checked_add(1) else {
        panic_catalogued(current_frame, b"P1505");
    };
    let Some(next_strong) = (*control).strong_references.checked_add(1) else {
        panic_catalogued(current_frame, b"P1503");
    };
    (*control).readonly_accesses = next_accesses;
    (*control).strong_references = next_strong;
    control
}

/// Acquires one exclusive writable access object and its strong ownership claim.
///
/// # Safety
///
/// `control` must point to a live writable control block.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_acquire_writable_access(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) -> *mut DrWritableSharedControlV1 {
    if (*control).readonly_accesses != 0 {
        panic_shared_access_conflict(
            current_frame,
            doria_diagnostic_catalogue::READONLY_THEN_WRITABLE_CONFLICT,
        );
    }
    if (*control).writable_access_active {
        panic_shared_access_conflict(
            current_frame,
            doria_diagnostic_catalogue::WRITABLE_THEN_WRITABLE_CONFLICT,
        );
    }
    let Some(next_strong) = (*control).strong_references.checked_add(1) else {
        panic_catalogued(current_frame, b"P1503");
    };
    (*control).strong_references = next_strong;
    (*control).writable_access_active = true;
    control
}

/// Releases a readonly access registration, then its strong ownership claim.
///
/// # Safety
///
/// `control` must hold a live readonly access registration.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_release_readonly_access(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) {
    debug_assert!(!control.is_null());
    debug_assert!((*control).readonly_accesses != 0);
    (*control).readonly_accesses -= 1;
    dr_v2_writable_shared_release(current_frame, control);
}

/// Releases a writable access registration, then its strong ownership claim.
///
/// # Safety
///
/// `control` must hold the active writable access registration.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_writable_shared_release_writable_access(
    current_frame: *const DrStackFrameV3,
    control: *mut DrWritableSharedControlV1,
) {
    debug_assert!(!control.is_null());
    debug_assert!((*control).writable_access_active);
    (*control).writable_access_active = false;
    dr_v2_writable_shared_release(current_frame, control);
}

/// Returns the payload behind a live readonly access object.
///
/// # Safety
///
/// `control` must hold a live readonly access registration.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_writable_shared_readonly_payload(
    control: *const DrWritableSharedControlV1,
) -> *mut u8 {
    debug_assert!(!control.is_null());
    debug_assert!((*control).readonly_accesses != 0);
    debug_assert!((*control).drop_payload.is_some());
    DrWritableSharedControlV1::payload(control)
}

/// Returns the payload behind a live writable access object.
///
/// # Safety
///
/// `control` must hold the active writable access registration.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_writable_shared_writable_payload(
    control: *const DrWritableSharedControlV1,
) -> *mut u8 {
    debug_assert!(!control.is_null());
    debug_assert!((*control).writable_access_active);
    debug_assert!((*control).drop_payload.is_some());
    DrWritableSharedControlV1::payload(control)
}

/// Returns the optional dynamic-class descriptor stored with a writable shared
/// payload or access object.
///
/// # Safety
///
/// `control` must point to a live writable-family control block.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_writable_shared_payload_descriptor(
    control: *const DrWritableSharedControlV1,
) -> *mut u8 {
    debug_assert!(!control.is_null());
    debug_assert!((*control).strong_references != 0);
    (*control).payload_descriptor
}

/// Gives the null device to each standard stream in `absent_at_start`
/// (Decision 0148 section 21: bit 0 standard input, 1 output, 2 error) that
/// is still absent, for a host that loads the shared runtime after it
/// started, as PHP output does. A stream the host found present at start
/// and that has closed since stays closed. Native process entry gives every
/// stream absent at entry the null device before any Doria code runs.
///
/// # Safety
///
/// Call it before the host uses its standard streams from another thread.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_provide_absent_streams(absent_at_start: u32) {
    device_io::provide_absent_streams(absent_at_start);
}

/// Invokes a generated Doria integer entry function and maps its result to a process status.
///
/// # Safety
///
/// `entry` must point to a generated function that implements `DrMainIntV2` and remains valid
/// for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_main_int(
    entry: DrMainIntV2,
    source_path: *const u8,
    source_path_length: usize,
    source_text: *const u8,
    source_text_length: usize,
    source_span_start: usize,
    source_span_end: usize,
) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    finish_main(process_status(
        entry(ptr::null()),
        source_path,
        source_path_length,
        source_text,
        source_text_length,
        source_span_start,
        source_span_end,
    ))
}

/// A `main` that returns leaves through the C runtime, not through
/// `exit_process`, so the terminal is put back and waiting console output is
/// written here.
unsafe fn finish_main(status: i32) -> i32 {
    terminal::process_ending();
    status
}

/// Maps a Doria `main(): int` result to a process status, panicking outside the
/// representable `0..=125` range.
unsafe fn process_status(
    status: i64,
    source_path: *const u8,
    source_path_length: usize,
    source_text: *const u8,
    source_text_length: usize,
    source_span_start: usize,
    source_span_end: usize,
) -> i32 {
    if (0..=125).contains(&status) {
        return status as i32;
    }

    static MAIN: &[u8] = b"main";
    let callable = DrCallableV1 {
        function_name: MAIN.as_ptr(),
        function_name_length: MAIN.len(),
        source_path,
        source_path_length,
        source_text,
        source_text_length,
        function_span_start: source_span_start,
        active_sites: ptr::null(),
    };
    let frame = DrStackFrameV3 {
        parent: ptr::null(),
        callable: &raw const callable,
        active_start: 0,
        active_end: (source_span_end - source_span_start) as u32,
    };
    panic_signed_fact(
        &frame,
        b"P1111",
        doria_diagnostic_catalogue::PROCESS_STATUS_FACT.as_bytes(),
        status,
    )
}

/// Invokes a Doria `main(List<string> $args): int`, building the argument list
/// from the platform argument vector and releasing it after `main` returns.
///
/// # Safety
///
/// `entry` must implement `DrMainIntArgsV2`. `argv` must be the argument vector
/// the process was started with, valid for `argc` entries.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_main_int_args(
    entry: DrMainIntArgsV2,
    argc: i32,
    argv: *const *const u8,
    args_type: usize,
    source_path: *const u8,
    source_path_length: usize,
    source_text: *const u8,
    source_text_length: usize,
    source_span_start: usize,
    source_span_end: usize,
) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    let args = entry_args::build(argc, argv);
    let home = [&args as *const *mut DrCollectionV1 as usize, args_type];
    // Validate before cleanup: an invalid status is an abort-only panic path.
    let status = process_status(
        entry(ptr::null(), home.as_ptr(), args),
        source_path,
        source_path_length,
        source_text,
        source_text_length,
        source_span_start,
        source_span_end,
    );
    entry_args::release(args);
    finish_main(status)
}

/// Invokes a Doria `main(List<string> $args): void`.
///
/// # Safety
///
/// `entry` must implement `DrMainVoidArgsV2`. `argv` must be the argument vector
/// the process was started with, valid for `argc` entries.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_main_void_args(
    entry: DrMainVoidArgsV2,
    argc: i32,
    argv: *const *const u8,
    args_type: usize,
) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    let args = entry_args::build(argc, argv);
    let home = [&args as *const *mut DrCollectionV1 as usize, args_type];
    entry(ptr::null(), home.as_ptr(), args);
    entry_args::release(args);
    finish_main(0)
}

/// Invokes a generated Doria void entry function.
///
/// # Safety
///
/// `entry` must point to a generated function that implements `DrMainVoidV2` and remains valid
/// for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_main_void(entry: DrMainVoidV2) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    entry(ptr::null());
    finish_main(0)
}

/// Invokes a checked Doria `main(): int` and reports an escaping Error as R1000.
///
/// # Safety
/// `entry` must implement the compiler's checked-entry ABI.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_main_checked_int(
    entry: DrMainCheckedIntV3,
    source_path: *const u8,
    source_path_length: usize,
    source_text: *const u8,
    source_text_length: usize,
    source_span_start: usize,
    source_span_end: usize,
) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    let mut value = 0_i64;
    let mut error = empty_error_carrier();
    finish_main(match entry(ptr::null(), &mut value, &mut error) {
        0 => process_status(
            value,
            source_path,
            source_path_length,
            source_text,
            source_text_length,
            source_span_start,
            source_span_end,
        ),
        1 => report_unhandled_error(error),
        _ => emergency_runtime_panic(),
    })
}

/// Invokes a checked Doria `main(): void` and reports an escaping Error as R1000.
///
/// # Safety
/// `entry` must implement the compiler's checked-entry ABI.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_main_checked_void(entry: DrMainCheckedVoidV3) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    let mut error = empty_error_carrier();
    finish_main(match entry(ptr::null(), &mut error) {
        0 => 0,
        1 => report_unhandled_error(error),
        _ => emergency_runtime_panic(),
    })
}

/// Invokes a checked Doria `main(List<string> $args): int`.
///
/// # Safety
/// `entry`, `argc`, and `argv` must satisfy the generated entry ABI.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_main_checked_int_args(
    entry: DrMainCheckedIntArgsV3,
    argc: i32,
    argv: *const *const u8,
    args_type: usize,
    source_path: *const u8,
    source_path_length: usize,
    source_text: *const u8,
    source_text_length: usize,
    source_span_start: usize,
    source_span_end: usize,
) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    let args = entry_args::build(argc, argv);
    let home = [&args as *const *mut DrCollectionV1 as usize, args_type];
    let mut value = 0_i64;
    let mut error = empty_error_carrier();
    let status = entry(ptr::null(), &mut value, &mut error, home.as_ptr(), args);
    entry_args::release(args);
    finish_main(match status {
        0 => process_status(
            value,
            source_path,
            source_path_length,
            source_text,
            source_text_length,
            source_span_start,
            source_span_end,
        ),
        1 => report_unhandled_error(error),
        _ => emergency_runtime_panic(),
    })
}

/// Invokes a checked Doria `main(List<string> $args): void`.
///
/// # Safety
/// `entry`, `argc`, and `argv` must satisfy the generated entry ABI.
#[no_mangle]
pub unsafe extern "C" fn dr_v3_main_checked_void_args(
    entry: DrMainCheckedVoidArgsV3,
    argc: i32,
    argv: *const *const u8,
    args_type: usize,
) -> i32 {
    device_io::provide_absent_streams(device_io::EVERY_STANDARD_STREAM);
    let args = entry_args::build(argc, argv);
    let home = [&args as *const *mut DrCollectionV1 as usize, args_type];
    let mut error = empty_error_carrier();
    let status = entry(ptr::null(), &mut error, home.as_ptr(), args);
    entry_args::release(args);
    finish_main(match status {
        0 => 0,
        1 => report_unhandled_error(error),
        _ => emergency_runtime_panic(),
    })
}

const fn empty_error_carrier() -> DrInterfaceCarrierV1 {
    DrInterfaceCarrierV1 {
        object: ptr::null_mut(),
        vtable: ptr::null(),
    }
}

unsafe fn report_unhandled_error(error: DrInterfaceCarrierV1) -> i32 {
    if error.object.is_null() || error.vtable.is_null() {
        emergency_runtime_panic();
    }
    let descriptor = &*error.vtable;
    let message_slot = error.object.add(descriptor.message_offset) as *const *const DrStringV1;
    let message = *message_slot;
    if descriptor.type_name.is_null() || message.is_null() {
        emergency_runtime_panic();
    }
    let origin_slot = error.object.add(descriptor.origin_offset) as *const *const DrErrorOriginV1;
    let origin = *origin_slot;

    if let Some(facts) = assertion_facts(error.object, descriptor) {
        let mut path_buffer = [0_u8; 4096];
        if let Some(channel_path) = runtime_assertion_channel_path(&mut path_buffer) {
            if !write_runtime_assertion_record(channel_path, descriptor, &facts, origin) {
                render_runtime_assertion(message, &facts, origin);
            }
        } else if !write_runtime_error_record(descriptor, message, origin, None) {
            render_runtime_assertion(message, &facts, origin);
        }
    } else {
        let transferred_byte_count = io_transferred_byte_count(error.object, descriptor);
        if !write_runtime_error_record(descriptor, message, origin, transferred_byte_count) {
            render_runtime_error(descriptor, message, origin, transferred_byte_count);
        }
    }
    (descriptor.drop)(ptr::null(), error.object);
    70
}

unsafe fn io_transferred_byte_count(
    object: *mut u8,
    descriptor: &DrInterfaceVtableV1,
) -> Option<i64> {
    if descriptor.io_progress_magic != IO_ERROR_PROGRESS_DESCRIPTOR_MAGIC
        || descriptor.type_name_length != IO_ERROR_TYPE.len()
        || core::slice::from_raw_parts(descriptor.type_name, descriptor.type_name_length)
            != IO_ERROR_TYPE
    {
        return None;
    }
    let offset = descriptor.io_transferred_byte_count_offset;
    let payload_offset = offset.checked_add(mem::size_of::<usize>())?;
    if payload_offset.checked_add(mem::size_of::<i64>())? > descriptor.class_size {
        return None;
    }
    if *(object.add(offset) as *const usize) == 1 {
        Some(ptr::read_unaligned(
            object.add(payload_offset).cast::<i64>(),
        ))
    } else {
        None
    }
}

unsafe fn assertion_facts(
    object: *mut u8,
    descriptor: &DrInterfaceVtableV1,
) -> Option<AssertionFactsV4> {
    if descriptor.assertion_magic != ASSERTION_ERROR_DESCRIPTOR_MAGIC
        || descriptor.assertion_offsets == 0
        || descriptor.type_name_length != ASSERTION_ERROR_TYPE.len()
        || core::slice::from_raw_parts(descriptor.type_name, descriptor.type_name_length)
            != ASSERTION_ERROR_TYPE
    {
        return None;
    }
    let offsets = core::slice::from_raw_parts(
        descriptor.assertion_offsets as *const usize,
        ASSERTION_FACT_COUNT,
    );
    let string = |index: usize| -> Option<*const DrStringV1> {
        let offset = offsets[index];
        if offset.checked_add(mem::size_of::<usize>())? > descriptor.class_size {
            return None;
        }
        let value = *(object.add(offset) as *const *const DrStringV1);
        (!value.is_null()).then_some(value)
    };
    let boolean = |index: usize| -> Option<bool> {
        let offset = offsets[index];
        if offset >= descriptor.class_size {
            return None;
        }
        match *object.add(offset) {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    };
    Some(AssertionFactsV4 {
        matcher: string(0)?,
        negated: boolean(1)?,
        actual_present: boolean(2)?,
        actual_type: string(3)?,
        actual_presentation: string(4)?,
        expected_present: boolean(5)?,
        expected_type: string(6)?,
        expected_presentation: string(7)?,
        difference_present: boolean(8)?,
        difference: string(9)?,
        user_message_present: boolean(10)?,
        user_message: string(11)?,
    })
}

unsafe fn render_runtime_assertion(
    message: *const DrStringV1,
    facts: &AssertionFactsV4,
    origin: *const DrErrorOriginV1,
) {
    write_panic_fragment(b"Error[R1001]: Assertion Failed");
    if !origin.is_null() {
        let callable = DrCallableV1 {
            function_name: (*origin).function_name,
            function_name_length: (*origin).function_name_length,
            source_path: (*origin).source_path,
            source_path_length: (*origin).source_path_length,
            source_text: (*origin).source_text,
            source_text_length: (*origin).source_text_length,
            function_span_start: (*origin).span_start,
            active_sites: ptr::null(),
        };
        let frame = DrStackFrameV3 {
            parent: ptr::null(),
            callable: &raw const callable,
            active_start: 0,
            active_end: ((*origin).span_end - (*origin).span_start) as u32,
        };
        render_runtime_where(&raw const frame, b"Assertion Failed Here");
    }
    if facts.expected_present {
        write_panic_fragment(b"\n\nExpected\n  ");
        write_panic_bytes(
            string_bytes(facts.expected_presentation),
            (*facts.expected_presentation).byte_length,
        );
    }
    if facts.actual_present {
        write_panic_fragment(b"\n\nActual\n  ");
        write_panic_bytes(
            string_bytes(facts.actual_presentation),
            (*facts.actual_presentation).byte_length,
        );
    }
    write_panic_fragment(b"\n\nWhy\n  ");
    write_safe_runtime_error_message(string_bytes(message), (*message).byte_length);
    write_panic_fragment(b"\n\nProcess Exited With Status 70\n");
}

unsafe fn render_runtime_error(
    descriptor: &DrInterfaceVtableV1,
    message: *const DrStringV1,
    origin: *const DrErrorOriginV1,
    transferred_byte_count: Option<i64>,
) {
    write_panic_fragment(b"Error[R1000]: Unhandled ");
    write_panic_bytes(descriptor.type_name, descriptor.type_name_length);
    if !origin.is_null() {
        let callable = DrCallableV1 {
            function_name: (*origin).function_name,
            function_name_length: (*origin).function_name_length,
            source_path: (*origin).source_path,
            source_path_length: (*origin).source_path_length,
            source_text: (*origin).source_text,
            source_text_length: (*origin).source_text_length,
            function_span_start: (*origin).span_start,
            active_sites: ptr::null(),
        };
        let frame = DrStackFrameV3 {
            parent: ptr::null(),
            callable: &raw const callable,
            active_start: 0,
            active_end: ((*origin).span_end - (*origin).span_start) as u32,
        };
        let Some(entry) = doria_diagnostic_catalogue::runtime_entry("R1000") else {
            emergency_runtime_panic();
        };
        render_runtime_where(&raw const frame, entry.primary_label.as_bytes());
    }
    if let Some(count) = transferred_byte_count {
        write_panic_fragment(b"\n\n");
        write_panic_fragment(
            doria_diagnostic_catalogue::IO_TRANSFERRED_BYTE_COUNT_HEADING.as_bytes(),
        );
        write_panic_fragment(b"\n  ");
        let mut buffer = [0_u8; 20];
        let (start, length) = signed_decimal(count, &mut buffer);
        write_panic_fragment(&buffer[start..start + length]);
    }
    write_panic_fragment(b"\n\nWhy\n  ");
    write_safe_runtime_error_message(string_bytes(message), (*message).byte_length);
    write_panic_fragment(b"\n\nProcess Exited With Status 70\n");
}

unsafe fn write_safe_runtime_error_message(bytes: *const u8, length: usize) {
    if bytes.is_null() && length != 0 {
        return;
    }
    let bytes = core::slice::from_raw_parts(bytes, length);
    doria_diagnostic_catalogue::write_terminal_safe_runtime_text(
        bytes,
        doria_diagnostic_catalogue::RuntimeTextPresentation::Human,
        |chunk| unsafe { write_panic_fragment(chunk) },
    );
}

/// Terminates a CRT-free native process with the supplied status.
///
/// Windows process wrappers call this instead of returning from the custom PE
/// entrypoint. Unix process wrappers return through their C startup code.
#[no_mangle]
pub extern "C" fn dr_v1_exit_process(status: i32) -> ! {
    unsafe { exit_process(status) }
}

/// Writes an exact byte sequence to stdout.
///
/// A closed downstream pipe exits cleanly with status 0. Other write failures panic.
///
/// # Safety
///
/// `bytes` must be readable for `byte_length` bytes. `current_frame` must be null or point to a
/// valid `DrStackFrameV3` chain whose frame and function-name storage remains live for the call.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_write_stdout(
    current_frame: *const DrStackFrameV3,
    bytes: *const u8,
    byte_length: usize,
) {
    match write_standard_stream(StandardStream::Stdout, bytes, byte_length) {
        WriteOutcome::Success => return,
        WriteOutcome::BrokenPipe => exit_process(0),
        WriteOutcome::OtherFailure(_) => {}
    }
    panic_catalogued(current_frame, b"P1407")
}

/// Writes an exact byte sequence to stderr.
///
/// A closed downstream pipe exits cleanly with status 0. Other failures exit with status 101.
///
/// # Safety
///
/// `bytes` must be readable for `byte_length` bytes.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_write_stderr(bytes: *const u8, byte_length: usize) {
    match write_standard_stream(StandardStream::Stderr, bytes, byte_length) {
        WriteOutcome::Success => {}
        WriteOutcome::BrokenPipe => exit_process(0),
        WriteOutcome::OtherFailure(_) => abort_process(PANIC_STATUS),
    }
}

/// # Safety
///
/// `current_frame` must be null or a valid generated frame chain.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_read_stdin_bytes(
    current_frame: *const DrStackFrameV3,
) -> *mut DrBytesV1 {
    let (loan, buffered) = line_io::take_buffered_input()
        .unwrap_or_else(|_| panic_catalogued(current_frame, b"P1403"));
    let mut capacity = 4096_usize;
    while capacity < buffered.length {
        let Some(next) = capacity.checked_mul(2) else {
            panic_catalogued(current_frame, b"P1302");
        };
        capacity = next;
    }
    let mut data = allocate(capacity);
    if data.is_null() {
        panic_catalogued(current_frame, b"P1302");
    }
    if buffered.length != 0 {
        ptr::copy_nonoverlapping(buffered.bytes, data, buffered.length);
    }
    let mut length = buffered.length;
    if buffered.eof {
        return bytes::from_owned(data, length);
    }
    loop {
        if length == capacity {
            let Some(next) = capacity.checked_mul(2) else {
                panic_catalogued(current_frame, b"P1302");
            };
            let replacement = allocate(next);
            if replacement.is_null() {
                deallocate(data);
                panic_catalogued(current_frame, b"P1302");
            }
            ptr::copy_nonoverlapping(data, replacement, length);
            deallocate(data);
            data = replacement;
            capacity = next;
        }
        match loan.read_bytes(data.add(length), capacity - length) {
            Ok(0) => return bytes::from_owned(data, length),
            Ok(read) => length += read,
            Err(_) => {
                deallocate(data);
                panic_catalogued(current_frame, b"P1403");
            }
        }
    }
}

/// Flushes stdout through the implementation-private standard-device abstraction.
///
/// # Safety
/// `current_frame` must be null or a valid frame chain for panic reporting.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_flush_stdout(current_frame: *const DrStackFrameV3) {
    match device_io::flush(StandardStream::Stdout) {
        WriteOutcome::Success => return,
        // A closed downstream pipe is the permanent clean status-0 exit, exactly as
        // for an ordinary write. It must never become a status-101 panic.
        WriteOutcome::BrokenPipe => exit_process(0),
        WriteOutcome::OtherFailure(_) => {}
    }
    panic_catalogued(current_frame, b"P1407")
}

/// Flushes stderr through the implementation-private standard-device abstraction.
///
/// # Safety
/// `current_frame` must be null or a valid frame chain for panic reporting.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_flush_stderr(current_frame: *const DrStackFrameV3) {
    match device_io::flush(StandardStream::Stderr) {
        WriteOutcome::Success => return,
        // A closed downstream pipe is the permanent clean status-0 exit, exactly as
        // for an ordinary write. It must never become a status-101 panic.
        WriteOutcome::BrokenPipe => exit_process(0),
        WriteOutcome::OtherFailure(_) => {}
    }
    panic_catalogued(current_frame, b"P1407")
}

/// Reads one UTF-8 line from stdin, returning null only for EOF before bytes.
///
/// The returned non-null string is owned. LF and CRLF endings are removed.
///
/// # Safety
/// `current_frame` must be null or a valid frame chain for panic reporting.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_read_stdin_line(
    current_frame: *const DrStackFrameV3,
) -> *mut DrStringV1 {
    match line_io::read_line() {
        Ok(line) => match line.bytes {
            Some((bytes, length)) => dr_v1_string_from_utf8(bytes, length),
            None => ptr::null_mut(),
        },
        Err(line_io::ReadLineError::InvalidUtf8 { .. }) => {
            panic_catalogued(current_frame, b"P1404")
        }
        Err(line_io::ReadLineError::Read(_)) => panic_catalogued(current_frame, b"P1403"),
        Err(line_io::ReadLineError::Allocation) => panic_catalogued(current_frame, b"P1206"),
    }
}

/// Writes a prompt to stdout, flushes stdout, and then reads one line from stdin.
///
/// This is the single runtime operation behind `read_line(string $prompt = "")`.
/// The ordering is observable and mandatory: the prompt is written exactly as
/// supplied with no added newline, stdout is flushed, and only then is stdin read.
/// The flush happens even when the prompt is empty, so output written earlier with
/// `echo` is visible before the program blocks for input.
///
/// A closed stdout pipe during the prompt write or flush is the permanent clean
/// status-0 exit and never reaches stdin. Other output failures raise P1407; input
/// failures keep their existing identities.
///
/// The prompt is borrowed for the duration of the write and is never retained.
///
/// # Safety
/// `prompt` must be null (treated as empty) or a valid `DrStringV1`. `current_frame`
/// must be null or a valid `DrStackFrameV3` chain for panic reporting.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_read_stdin_line_prompted(
    current_frame: *const DrStackFrameV3,
    prompt: *const DrStringV1,
) -> *mut DrStringV1 {
    // 1. Write the prompt exactly. A zero-length write is skipped, but the flush
    //    below is never skipped.
    let prompt_length = if prompt.is_null() {
        0
    } else {
        (*prompt).byte_length
    };
    if prompt_length > 0 {
        match write_standard_stream(StandardStream::Stdout, string_bytes(prompt), prompt_length) {
            WriteOutcome::Success => {}
            WriteOutcome::BrokenPipe => exit_process(0),
            WriteOutcome::OtherFailure(_) => panic_catalogued(current_frame, b"P1407"),
        }
    }

    // 2. Flush stdout before reading, so the prompt is observable while the program
    //    waits for input.
    match device_io::flush(StandardStream::Stdout) {
        WriteOutcome::Success => {}
        WriteOutcome::BrokenPipe => exit_process(0),
        WriteOutcome::OtherFailure(_) => panic_catalogued(current_frame, b"P1407"),
    }

    // 3. Read one line under the existing line discipline.
    dr_v2_read_stdin_line(current_frame)
}

/// # Safety
///
/// `path` must point to a live runtime string and `current_frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_read_file_bytes(
    current_frame: *const DrStackFrameV3,
    path: *const DrStringV1,
) -> *mut DrBytesV1 {
    let path = core::slice::from_raw_parts(string_bytes(path), (*path).byte_length);
    match file_io::read_file(path) {
        Ok(contents) => {
            let (data, length) = contents.into_raw_parts();
            bytes::from_owned(data, length)
        }
        Err(file_io::FileError::PathNul) => panic_catalogued(current_frame, b"P1405"),
        Err(file_io::FileError::Allocation) => panic_catalogued(current_frame, b"P1302"),
        Err(_) => panic_catalogued(current_frame, b"P1401"),
    }
}

unsafe fn panic_catalogued(current_frame: *const DrStackFrameV3, code: &'static [u8]) -> ! {
    dr_v2_panic_code(current_frame, code.as_ptr(), code.len(), ptr::null(), 0)
}

unsafe fn panic_signed_fact(
    current_frame: *const DrStackFrameV3,
    code: &'static [u8],
    name: &'static [u8],
    value: i64,
) -> ! {
    dr_v2_panic_signed_fact(
        current_frame,
        code.as_ptr(),
        code.len(),
        name.as_ptr(),
        name.len(),
        value,
    )
}

unsafe fn panic_shared_access_conflict(
    current_frame: *const DrStackFrameV3,
    reason: &'static str,
) -> ! {
    let fact = DrRuntimeFactV2 {
        name: doria_diagnostic_catalogue::SHARED_ACCESS_CONFLICT_REASON_FACT.as_ptr(),
        name_length: doria_diagnostic_catalogue::SHARED_ACCESS_CONFLICT_REASON_FACT.len(),
        kind: RUNTIME_FACT_STATIC_STRING,
        value: reason.as_ptr() as u64,
        value_length: reason.len(),
    };
    dr_v2_panic_code_with_facts(
        current_frame,
        b"P1501".as_ptr(),
        5,
        ptr::null(),
        0,
        &fact,
        1,
    )
}

/// Reports a fatal Doria panic and exits the process with status 101.
///
/// # Safety
///
/// `message` must be readable for `message_length` bytes. `current_frame` must be null or point to
/// a finite, valid `DrStackFrameV3` chain whose frames and function-name byte ranges remain live
/// until process termination.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_panic(
    current_frame: *const DrStackFrameV3,
    message: *const u8,
    message_length: usize,
) -> ! {
    dr_v2_panic_code(current_frame, b"P1000".as_ptr(), 5, message, message_length)
}

/// Reports a catalogued fatal Doria panic and exits with status 101.
///
/// This is the source-aware V2 panic ABI. `code` must identify an entry in the
/// shared diagnostic catalogue. The optional message is used only for
/// user-authored `panic(...)`; built-in outcomes derive their public prose from
/// the catalogue.
///
/// # Safety
///
/// All byte ranges and every frame in `current_frame` must remain readable
/// until process termination.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_panic_code(
    current_frame: *const DrStackFrameV3,
    code: *const u8,
    code_length: usize,
    message: *const u8,
    message_length: usize,
) -> ! {
    dr_v2_panic_code_with_facts(
        current_frame,
        code,
        code_length,
        message,
        message_length,
        ptr::null(),
        0,
    )
}

/// Reports a catalogued panic carrying one signed-integer fact.
///
/// # Safety
///
/// The code and fact-name byte ranges and every frame in `current_frame` must
/// remain readable until process termination.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_panic_signed_fact(
    current_frame: *const DrStackFrameV3,
    code: *const u8,
    code_length: usize,
    fact_name: *const u8,
    fact_name_length: usize,
    value: i64,
) -> ! {
    let fact = DrRuntimeFactV2 {
        name: fact_name,
        name_length: fact_name_length,
        kind: RUNTIME_FACT_SIGNED,
        value: value as u64,
        value_length: 0,
    };
    dr_v2_panic_code_with_facts(current_frame, code, code_length, ptr::null(), 0, &fact, 1)
}

/// Reports a byte/collection bounds panic with the canonical index and length
/// facts.
///
/// # Safety
///
/// The code byte range and every frame in `current_frame` must remain readable
/// until process termination.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_panic_index_out_of_bounds(
    current_frame: *const DrStackFrameV3,
    code: *const u8,
    code_length: usize,
    index: i64,
    length: usize,
) -> ! {
    let facts = [
        DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::INDEX_FACT.as_ptr(),
            name_length: doria_diagnostic_catalogue::INDEX_FACT.len(),
            kind: RUNTIME_FACT_SIGNED,
            value: index as u64,
            value_length: 0,
        },
        DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::INDEXED_LENGTH_FACT.as_ptr(),
            name_length: doria_diagnostic_catalogue::INDEXED_LENGTH_FACT.len(),
            kind: RUNTIME_FACT_UNSIGNED,
            value: length as u64,
            value_length: 0,
        },
    ];
    dr_v2_panic_code_with_facts(
        current_frame,
        code,
        code_length,
        ptr::null(),
        0,
        facts.as_ptr(),
        facts.len(),
    )
}

#[no_mangle]
/// Reports the catalogued empty-padding panic with the facts required by
/// `P1203`.
///
/// # Safety
///
/// `current_frame` must be null or identify a valid bounded V2 frame chain,
/// and `value` must identify a live runtime string until process termination.
pub unsafe extern "C" fn dr_v2_panic_string_padding_empty(
    current_frame: *const DrStackFrameV3,
    pad_start: u8,
    value: *const DrStringV1,
    current_grapheme_length: usize,
    requested_grapheme_length: i64,
    padding_grapheme_length: usize,
) -> ! {
    let operation = match pad_start {
        0 => b"padEnd".as_slice(),
        1 => b"padStart".as_slice(),
        _ => emergency_runtime_panic(),
    };
    let facts = [
        DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::STRING_PADDING_OPERATION_FACT.as_ptr(),
            name_length: doria_diagnostic_catalogue::STRING_PADDING_OPERATION_FACT.len(),
            kind: RUNTIME_FACT_STATIC_STRING,
            value: operation.as_ptr() as u64,
            value_length: operation.len(),
        },
        DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::STRING_PADDING_VALUE_FACT.as_ptr(),
            name_length: doria_diagnostic_catalogue::STRING_PADDING_VALUE_FACT.len(),
            kind: RUNTIME_FACT_STATIC_STRING,
            value: dr_v1_string_data(value) as u64,
            value_length: dr_v1_string_byte_length(value),
        },
        DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::STRING_PADDING_CURRENT_LENGTH_FACT.as_ptr(),
            name_length: doria_diagnostic_catalogue::STRING_PADDING_CURRENT_LENGTH_FACT.len(),
            kind: RUNTIME_FACT_UNSIGNED,
            value: current_grapheme_length as u64,
            value_length: 0,
        },
        DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::STRING_PADDING_REQUESTED_GRAPHEME_LENGTH_FACT
                .as_ptr(),
            name_length: doria_diagnostic_catalogue::STRING_PADDING_REQUESTED_GRAPHEME_LENGTH_FACT
                .len(),
            kind: RUNTIME_FACT_SIGNED,
            value: requested_grapheme_length as u64,
            value_length: 0,
        },
        DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::STRING_PADDING_PADDING_LENGTH_FACT.as_ptr(),
            name_length: doria_diagnostic_catalogue::STRING_PADDING_PADDING_LENGTH_FACT.len(),
            kind: RUNTIME_FACT_UNSIGNED,
            value: padding_grapheme_length as u64,
            value_length: 0,
        },
    ];
    dr_v2_panic_code_with_facts(
        current_frame,
        b"P1203".as_ptr(),
        5,
        ptr::null(),
        0,
        facts.as_ptr(),
        facts.len(),
    )
}

/// Source-aware V2 panic entry with typed dynamic facts.
///
/// # Safety
///
/// `facts` must contain `fact_count` valid records whose names remain live.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_panic_code_with_facts(
    current_frame: *const DrStackFrameV3,
    code: *const u8,
    code_length: usize,
    message: *const u8,
    message_length: usize,
    facts: *const DrRuntimeFactV2,
    fact_count: usize,
) -> ! {
    if code.is_null()
        || (message_length != 0 && message.is_null())
        || (fact_count != 0 && facts.is_null())
    {
        emergency_runtime_panic();
    }
    let code_bytes = core::slice::from_raw_parts(code, code_length);
    let code_text = core::str::from_utf8(code_bytes).unwrap_or("P1001");
    let Some(entry) = doria_diagnostic_catalogue::runtime_entry(code_text) else {
        emergency_runtime_panic();
    };
    let transport_fact_names = if entry.code == "P1000" {
        entry
            .fact_names
            .strip_prefix(&["message"])
            .unwrap_or(entry.fact_names)
    } else {
        entry.fact_names
    };
    if !runtime_facts_match(transport_fact_names, facts, fact_count) {
        emergency_runtime_panic();
    }
    if entry.code == "P1501" && !shared_access_conflict_fact_matches(facts, fact_count) {
        emergency_runtime_panic();
    }
    if entry.code == "P1203" && !string_padding_operation_fact_matches(facts, fact_count) {
        emergency_runtime_panic();
    }

    // A host running this program's regions renders the panic itself
    // (Decision 0148 section 23) and never returns.
    region::report_to_host(
        current_frame,
        entry.code.as_bytes(),
        message,
        message_length,
        facts,
        fact_count,
    );
    if write_runtime_outcome_record(
        current_frame,
        entry.code.as_bytes(),
        message,
        message_length,
        facts,
        fact_count,
    ) {
        abort_process(PANIC_STATUS)
    }

    write_panic_fragment(b"Panic[");
    write_panic_fragment(entry.code.as_bytes());
    write_panic_fragment(b"]: ");
    write_panic_fragment(entry.title.as_bytes());

    if !current_frame.is_null() {
        render_runtime_where(current_frame, entry.primary_label.as_bytes());
    }
    write_panic_fragment(b"\n\nWhy\n");
    if entry.code == "P1203" && fact_count == 5 {
        write_panic_fragment(b"`");
        write_panic_bytes((*facts).value as *const u8, (*facts).value_length);
        write_panic_fragment(b"` was asked to extend `\"");
        write_panic_bytes(
            (*facts.add(1)).value as *const u8,
            (*facts.add(1)).value_length,
        );
        write_panic_fragment(b"\"` from ");
        write_usize((*facts.add(2)).value as usize);
        write_panic_fragment(b" to ");
        write_usize((*facts.add(3)).value as usize);
        write_panic_fragment(b" graphemes,\nbut an empty padding string cannot add any graphemes.");
    } else if entry.code == "P1501" && fact_count == 1 {
        write_panic_bytes((*facts).value as *const u8, (*facts).value_length);
    } else {
        write_panic_fragment(entry.explanation.as_bytes());
    }
    if (entry.code == "P1000" || entry.code == "P1001") && message_length != 0 {
        write_panic_fragment(b"\n\nNote\n");
        write_panic_bytes(message, message_length);
    }
    if !current_frame.is_null() {
        write_panic_fragment(b"\n\nCall Path");
        let mut call = Activation::innermost(current_frame);
        while !call.is_none() {
            write_panic_fragment(b"\n");
            write_panic_bytes(
                call.callable().function_name,
                call.callable().function_name_length,
            );
            if call.callable().source_path_length != 0 {
                write_panic_fragment(b" \xc2\xb7 ");
                write_panic_bytes(
                    call.callable().source_path,
                    call.callable().source_path_length,
                );
                write_panic_fragment(b":");
                write_usize(source_line(
                    call.callable().source_text,
                    call.callable().source_text_length,
                    call.span().0,
                ));
            }
            call = call.caller();
        }
    }
    write_panic_fragment(b"\n\nProcess Exited With Status 101\n");
    abort_process(PANIC_STATUS)
}

unsafe fn shared_access_conflict_fact_matches(
    facts: *const DrRuntimeFactV2,
    fact_count: usize,
) -> bool {
    if fact_count != 1 || facts.is_null() || (*facts).kind != RUNTIME_FACT_STATIC_STRING {
        return false;
    }
    let value = core::slice::from_raw_parts((*facts).value as *const u8, (*facts).value_length);
    core::str::from_utf8(value)
        .is_ok_and(doria_diagnostic_catalogue::is_shared_access_conflict_reason)
}

unsafe fn string_padding_operation_fact_matches(
    facts: *const DrRuntimeFactV2,
    fact_count: usize,
) -> bool {
    if fact_count != 5 || facts.is_null() || (*facts).kind != RUNTIME_FACT_STATIC_STRING {
        return false;
    }
    let value = core::slice::from_raw_parts((*facts).value as *const u8, (*facts).value_length);
    core::str::from_utf8(value).is_ok_and(doria_diagnostic_catalogue::is_string_padding_operation)
}

unsafe fn runtime_facts_match(
    expected: &[&str],
    facts: *const DrRuntimeFactV2,
    fact_count: usize,
) -> bool {
    if fact_count != expected.len() {
        return false;
    }
    for (index, expected_name) in expected.iter().enumerate() {
        let fact = &*facts.add(index);
        if fact.name.is_null()
            || fact.name_length != expected_name.len()
            || !(1..=4).contains(&fact.kind)
            || core::slice::from_raw_parts(fact.name, fact.name_length) != expected_name.as_bytes()
            || (fact.kind == 4 && fact.value_length != 0 && fact.value == 0)
        {
            return false;
        }
    }
    true
}

unsafe fn emergency_runtime_panic() -> ! {
    write_panic_fragment(
        b"Panic[P1001]: Runtime Diagnostic Failed\n\nProcess Exited With Status 101\n",
    );
    abort_process(PANIC_STATUS)
}

struct PrivateRecordWriter<'path> {
    path: &'path [u8],
    published: bool,
}

impl<'path> PrivateRecordWriter<'path> {
    unsafe fn begin(path: &'path [u8], header: &[u8]) -> Option<Self> {
        if file_io::write_file(path, header).is_err() {
            let _ = file_io::remove_file(path);
            return None;
        }
        Some(Self {
            path,
            published: false,
        })
    }

    unsafe fn append(&mut self, bytes: &[u8]) -> bool {
        file_io::append_file(self.path, bytes).is_ok()
    }

    fn publish(mut self) -> bool {
        self.published = true;
        true
    }
}

impl Drop for PrivateRecordWriter<'_> {
    fn drop(&mut self) {
        if !self.published {
            unsafe {
                let _ = file_io::remove_file(self.path);
            }
        }
    }
}

unsafe fn write_runtime_error_record(
    descriptor: &DrInterfaceVtableV1,
    message: *const DrStringV1,
    origin: *const DrErrorOriginV1,
    transferred_byte_count: Option<i64>,
) -> bool {
    const MAX_TYPE: usize = 4096;
    const MAX_PATH: usize = 4096;
    const MAX_SOURCE: usize = 4 * 1024 * 1024;
    const MAX_FUNCTION: usize = 1024;

    let mut path_buffer = [0_u8; MAX_PATH];
    let Some((channel_path, version)) = runtime_error_channel_path(&mut path_buffer) else {
        return false;
    };
    let known_origin = !origin.is_null();
    let (path_length, source_length, function_length, span_start, span_end) = if known_origin {
        (
            (*origin).source_path_length,
            (*origin).source_text_length,
            (*origin).function_name_length,
            (*origin).span_start,
            (*origin).span_end,
        )
    } else {
        (0, 0, 0, 0, 0)
    };
    if descriptor.type_name_length > MAX_TYPE
        || path_length > MAX_PATH
        || source_length > MAX_SOURCE
        || function_length > MAX_FUNCTION
    {
        return false;
    }

    let mut header = [0_u8; 60];
    header[..8].copy_from_slice(if version == 5 {
        b"DORIAO5\0"
    } else {
        b"DORIAO3\0"
    });
    put_u16(&mut header[8..10], version);
    put_u32(&mut header[10..14], descriptor.type_name_length as u32);
    put_u64(&mut header[14..22], (*message).byte_length as u64);
    put_u32(&mut header[22..26], path_length as u32);
    put_u32(&mut header[26..30], source_length as u32);
    put_u32(&mut header[30..34], function_length as u32);
    header[34] = u8::from(known_origin);
    put_u64(&mut header[35..43], span_start as u64);
    put_u64(&mut header[43..51], span_end as u64);
    header[51] = u8::from(transferred_byte_count.is_some());
    put_u64(
        &mut header[52..60],
        transferred_byte_count.unwrap_or(0) as u64,
    );

    let header_length = if version == 5 { 60 } else { 51 };
    let Some(mut record) = PrivateRecordWriter::begin(channel_path, &header[..header_length])
    else {
        return false;
    };
    if !record.append(core::slice::from_raw_parts(
        descriptor.type_name,
        descriptor.type_name_length,
    )) || !record.append(core::slice::from_raw_parts(
        string_bytes(message),
        (*message).byte_length,
    )) || (known_origin
        && (!record.append(core::slice::from_raw_parts(
            (*origin).source_path,
            path_length,
        )) || !record.append(core::slice::from_raw_parts(
            (*origin).source_text,
            source_length,
        )) || !record.append(core::slice::from_raw_parts(
            (*origin).function_name,
            function_length,
        ))))
    {
        return false;
    }
    record.publish()
}

unsafe fn write_runtime_assertion_record(
    channel_path: &[u8],
    descriptor: &DrInterfaceVtableV1,
    facts: &AssertionFactsV4,
    origin: *const DrErrorOriginV1,
) -> bool {
    const MAX_TYPE: usize = 4096;
    const MAX_MATCHER: usize = 64;
    const MAX_PRESENTATION: usize = 4096;
    const MAX_TEXT: usize = 64 * 1024;
    const MAX_PATH: usize = 4096;
    const MAX_SOURCE: usize = 4 * 1024 * 1024;
    const MAX_FUNCTION: usize = 1024;

    let known_origin = !origin.is_null();
    let (path_length, source_length, function_length, span_start, span_end) = if known_origin {
        (
            (*origin).source_path_length,
            (*origin).source_text_length,
            (*origin).function_name_length,
            (*origin).span_start,
            (*origin).span_end,
        )
    } else {
        (0, 0, 0, 0, 0)
    };
    let strings = [
        facts.matcher,
        facts.actual_type,
        facts.actual_presentation,
        facts.expected_type,
        facts.expected_presentation,
        facts.difference,
        facts.user_message,
    ];
    if descriptor.type_name_length > MAX_TYPE
        || (*facts.matcher).byte_length > MAX_MATCHER
        || (*facts.actual_type).byte_length > MAX_TYPE
        || (*facts.actual_presentation).byte_length > MAX_PRESENTATION
        || (*facts.expected_type).byte_length > MAX_TYPE
        || (*facts.expected_presentation).byte_length > MAX_PRESENTATION
        || (*facts.difference).byte_length > MAX_PRESENTATION
        || (*facts.user_message).byte_length > MAX_TEXT
        || path_length > MAX_PATH
        || source_length > MAX_SOURCE
        || function_length > MAX_FUNCTION
        || strings.iter().any(|value| value.is_null())
    {
        return false;
    }

    let mut header = [0_u8; 83];
    header[..8].copy_from_slice(b"DORIAO4\0");
    put_u16(&mut header[8..10], 4);
    put_u32(&mut header[10..14], descriptor.type_name_length as u32);
    put_u32(&mut header[14..18], 70);
    header[18] = 1;
    put_u32(&mut header[19..23], (*facts.matcher).byte_length as u32);
    header[23] = u8::from(facts.negated);
    header[24] = u8::from(facts.actual_present);
    put_u32(&mut header[25..29], (*facts.actual_type).byte_length as u32);
    put_u32(
        &mut header[29..33],
        (*facts.actual_presentation).byte_length as u32,
    );
    header[33] = u8::from(facts.expected_present);
    put_u32(
        &mut header[34..38],
        (*facts.expected_type).byte_length as u32,
    );
    put_u32(
        &mut header[38..42],
        (*facts.expected_presentation).byte_length as u32,
    );
    header[42] = u8::from(facts.difference_present);
    put_u32(&mut header[43..47], (*facts.difference).byte_length as u32);
    header[47] = u8::from(facts.user_message_present);
    put_u32(
        &mut header[48..52],
        (*facts.user_message).byte_length as u32,
    );
    put_u32(&mut header[52..56], path_length as u32);
    put_u32(&mut header[56..60], source_length as u32);
    put_u32(&mut header[60..64], function_length as u32);
    header[64] = u8::from(known_origin);
    put_u64(&mut header[65..73], span_start as u64);
    put_u64(&mut header[73..81], span_end as u64);
    put_u16(&mut header[81..83], 0);

    let Some(mut record) = PrivateRecordWriter::begin(channel_path, &header) else {
        return false;
    };
    if !record.append(core::slice::from_raw_parts(
        descriptor.type_name,
        descriptor.type_name_length,
    )) || strings.iter().any(|value| {
        !record.append(core::slice::from_raw_parts(
            string_bytes(*value),
            (**value).byte_length,
        ))
    }) || (known_origin
        && (!record.append(core::slice::from_raw_parts(
            (*origin).source_path,
            path_length,
        )) || !record.append(core::slice::from_raw_parts(
            (*origin).source_text,
            source_length,
        )) || !record.append(core::slice::from_raw_parts(
            (*origin).function_name,
            function_length,
        ))))
    {
        return false;
    }
    record.publish()
}

unsafe fn write_runtime_outcome_record(
    current_frame: *const DrStackFrameV3,
    code: &[u8],
    message: *const u8,
    message_length: usize,
    facts: *const DrRuntimeFactV2,
    fact_count: usize,
) -> bool {
    const MAX_CODE: usize = 16;
    const MAX_MESSAGE: usize = 64 * 1024;
    const MAX_PATH: usize = 4096;
    const MAX_SOURCE: usize = 4 * 1024 * 1024;
    const MAX_FUNCTION: usize = 1024;
    const MAX_FRAMES: usize = 128;
    const MAX_FACTS: usize = 32;

    let mut path_buffer = [0_u8; MAX_PATH];
    let Some(channel_path) = runtime_outcome_channel_path(&mut path_buffer) else {
        return false;
    };
    if current_frame.is_null()
        || code.len() > MAX_CODE
        || message_length > MAX_MESSAGE
        || (*current_frame).callable().source_path_length > MAX_PATH
        || (*current_frame).callable().source_text_length > MAX_SOURCE
        || (*current_frame).callable().function_name_length > MAX_FUNCTION
        || fact_count > MAX_FACTS
    {
        return false;
    }
    let mut frame_count = 0_usize;
    let mut call = Activation::innermost(current_frame);
    while !call.is_none() {
        if frame_count == MAX_FRAMES
            || call.callable().function_name_length > MAX_FUNCTION
            || call.callable().source_path_length > MAX_PATH
        {
            return false;
        }
        frame_count += 1;
        call = call.caller();
    }

    for index in 0..fact_count {
        if (*facts.add(index)).name_length > 1024
            || !(1..=4).contains(&(*facts.add(index)).kind)
            || (*facts.add(index)).value_length > MAX_MESSAGE
        {
            return false;
        }
    }

    let mut header = [0_u8; 46];
    header[..8].copy_from_slice(b"DORIAO2\0");
    put_u16(&mut header[8..10], 2);
    put_u16(&mut header[10..12], code.len() as u16);
    put_u32(&mut header[12..16], message_length as u32);
    put_u32(
        &mut header[16..20],
        (*current_frame).callable().source_path_length as u32,
    );
    put_u32(
        &mut header[20..24],
        (*current_frame).callable().source_text_length as u32,
    );
    put_u16(
        &mut header[24..26],
        (*current_frame).callable().function_name_length as u16,
    );
    put_u16(&mut header[26..28], frame_count as u16);
    put_u16(&mut header[28..30], fact_count as u16);
    put_u64(
        &mut header[30..38],
        (*current_frame).active_span_start() as u64,
    );
    put_u64(
        &mut header[38..46],
        (*current_frame).active_span_end() as u64,
    );

    let Some(mut record) = PrivateRecordWriter::begin(channel_path, &header) else {
        return false;
    };
    if !record.append(code)
        || (message_length != 0
            && !record.append(core::slice::from_raw_parts(message, message_length)))
        || !record.append(core::slice::from_raw_parts(
            (*current_frame).callable().source_path,
            (*current_frame).callable().source_path_length,
        ))
        || !record.append(core::slice::from_raw_parts(
            (*current_frame).callable().source_text,
            (*current_frame).callable().source_text_length,
        ))
        || !record.append(core::slice::from_raw_parts(
            (*current_frame).callable().function_name,
            (*current_frame).callable().function_name_length,
        ))
    {
        return false;
    }

    for index in 0..fact_count {
        let fact = &*facts.add(index);
        let mut fact_header = [0_u8; 15];
        put_u16(&mut fact_header[..2], fact.name_length as u16);
        fact_header[2] = fact.kind as u8;
        put_u64(&mut fact_header[3..11], fact.value);
        put_u32(&mut fact_header[11..15], fact.value_length as u32);
        if !record.append(&fact_header)
            || !record.append(core::slice::from_raw_parts(fact.name, fact.name_length))
            || (fact.kind == 4
                && fact.value_length != 0
                && !record.append(core::slice::from_raw_parts(
                    fact.value as *const u8,
                    fact.value_length,
                )))
        {
            return false;
        }
    }

    call = Activation::innermost(current_frame);
    while !call.is_none() {
        let mut frame_header = [0_u8; 22];
        put_u16(
            &mut frame_header[..2],
            call.callable().function_name_length as u16,
        );
        put_u32(
            &mut frame_header[2..6],
            call.callable().source_path_length as u32,
        );
        put_u64(&mut frame_header[6..14], call.span().0 as u64);
        put_u64(&mut frame_header[14..22], call.span().1 as u64);
        if !record.append(&frame_header)
            || !record.append(core::slice::from_raw_parts(
                call.callable().function_name,
                call.callable().function_name_length,
            ))
            || !record.append(core::slice::from_raw_parts(
                call.callable().source_path,
                call.callable().source_path_length,
            ))
        {
            return false;
        }
        call = call.caller();
    }
    record.publish()
}

fn put_u16(target: &mut [u8], value: u16) {
    target.copy_from_slice(&value.to_le_bytes());
}

fn put_u32(target: &mut [u8], value: u32) {
    target.copy_from_slice(&value.to_le_bytes());
}

fn put_u64(target: &mut [u8], value: u64) {
    target.copy_from_slice(&value.to_le_bytes());
}

#[cfg(unix)]
unsafe fn runtime_channel_path_length(name: &[u8], buffer: &mut [u8]) -> Result<Option<usize>, ()> {
    let value = getenv(name.as_ptr());
    if value.is_null() {
        return Ok(None);
    }
    for (index, destination) in buffer.iter_mut().enumerate() {
        let byte = *value.add(index);
        if byte == 0 {
            return Ok(Some(index));
        }
        *destination = byte;
    }
    Err(())
}

#[cfg(windows)]
unsafe fn runtime_channel_path_length(name: &[u8], buffer: &mut [u8]) -> Result<Option<usize>, ()> {
    let length = GetEnvironmentVariableA(
        name.as_ptr(),
        buffer.as_mut_ptr(),
        buffer.len().try_into().map_err(|_| ())?,
    ) as usize;
    if length >= buffer.len() {
        Err(())
    } else {
        Ok((length != 0).then_some(length))
    }
}

unsafe fn runtime_outcome_channel_path(buffer: &mut [u8]) -> Option<&[u8]> {
    let length = runtime_channel_path_length(b"DORIA_RUNTIME_OUTCOME_V2\0", buffer).ok()??;
    Some(&buffer[..length])
}

unsafe fn runtime_error_channel_path(buffer: &mut [u8]) -> Option<(&[u8], u16)> {
    let (length, version) = match runtime_channel_path_length(b"DORIA_RUNTIME_OUTCOME_V5\0", buffer)
    {
        Ok(Some(length)) => (length, 5),
        Ok(None) => (
            runtime_channel_path_length(b"DORIA_RUNTIME_OUTCOME_V3\0", buffer).ok()??,
            3,
        ),
        // A requested but invalid v5 channel must not silently publish a
        // lossy v3 record. The caller renders the complete diagnostic instead.
        Err(()) => return None,
    };
    Some((&buffer[..length], version))
}

unsafe fn runtime_assertion_channel_path(buffer: &mut [u8]) -> Option<&[u8]> {
    let length = runtime_channel_path_length(b"DORIA_RUNTIME_OUTCOME_V4\0", buffer).ok()??;
    Some(&buffer[..length])
}

unsafe fn render_runtime_where(frame: *const DrStackFrameV3, primary_label: &[u8]) {
    let line = source_line(
        (*frame).callable().source_text,
        (*frame).callable().source_text_length,
        (*frame).active_span_start(),
    );
    write_panic_fragment(b"\n\nWhere\n");
    write_panic_bytes(
        (*frame).callable().source_path,
        (*frame).callable().source_path_length,
    );
    write_panic_fragment(b" \xc2\xb7 line ");
    write_usize(line);
    write_panic_fragment(b" \xc2\xb7 ");
    write_panic_bytes(
        (*frame).callable().function_name,
        (*frame).callable().function_name_length,
    );

    if (*frame).callable().source_text_length == 0 {
        return;
    }
    let source = core::slice::from_raw_parts(
        (*frame).callable().source_text,
        (*frame).callable().source_text_length,
    );
    let gutter = excerpt_gutter(source, (*frame).active_span_end());
    excerpt_lines(
        source,
        (*frame).active_span_start(),
        (*frame).active_span_end(),
        |line_number, marker_offset, marker_width, visible| {
            let digits = decimal_digits(line_number);
            if line_number == line {
                write_panic_fragment(b"\n\n");
            } else {
                write_panic_fragment(b"\n");
            }
            for _ in digits..gutter {
                write_panic_fragment(b" ");
            }
            write_usize(line_number);
            if let Some(visible) = visible {
                write_panic_fragment(source_excerpt::GUTTER_GAP.as_bytes());
                visible(&mut |bytes| write_panic_fragment(bytes));
            }
            write_panic_fragment(b"\n");
            for _ in 0..(gutter + source_excerpt::GUTTER_GAP.len() + marker_offset) {
                write_panic_fragment(b" ");
            }
            for _ in 0..marker_width {
                write_panic_fragment(b"^");
            }
            if line_number == line {
                write_panic_fragment(b"\n");
                for _ in 0..(gutter + source_excerpt::GUTTER_GAP.len() + marker_offset) {
                    write_panic_fragment(b" ");
                }
                write_panic_fragment(primary_label);
            }
        },
    );
}

/// The gutter width of an excerpt of `source` whose span ends at `end`.
fn excerpt_gutter(source: &[u8], end: usize) -> usize {
    let final_line = unsafe { source_line(source.as_ptr(), source.len(), end) };
    decimal_digits(final_line).max(source_excerpt::MINIMUM_GUTTER_WIDTH)
}

/// Each line of the excerpt of `source` that marks `start..end`, as a panic
/// report's `Where` shows it: the line's number, the marker's offset and
/// width, and the writer of its visible text, `None` when it shows none.
/// Nothing when `source` is not UTF-8.
fn excerpt_lines(
    source: &[u8],
    start: usize,
    end: usize,
    mut each: impl FnMut(usize, usize, usize, Option<&dyn Fn(&mut dyn FnMut(&[u8]))>),
) {
    let Ok(text) = core::str::from_utf8(source) else {
        return;
    };
    let start = start.min(source.len());
    let end = end.max(start).min(source.len());
    let mut line_number = unsafe { source_line(source.as_ptr(), source.len(), start) };
    let mut line_start = source[..start]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let final_line = unsafe { source_line(source.as_ptr(), source.len(), end) };
    while line_number <= final_line && line_start <= source.len() {
        let untrimmed_end = source[line_start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(source.len(), |index| line_start + index);
        let raw_line = text[line_start..untrimmed_end].trim_end_matches('\r');
        let line_end = line_start + raw_line.len();
        let marker_start = start.max(line_start).min(line_end);
        let marker_end = end.min(line_end).max(marker_start);
        let excerpt = SourceExcerpt::new(
            raw_line,
            Some((marker_start - line_start, marker_end - line_start)),
            source_excerpt::DEFAULT_TERMINAL_WIDTH,
            doria_unicode::grapheme_boundaries,
            UnicodeWidthStr::width,
        );
        let visible = |write: &mut dyn FnMut(&[u8])| excerpt.write(|bytes| write(bytes));
        each(
            line_number,
            excerpt.marker_offset,
            excerpt.marker_width,
            (!excerpt.is_empty()).then_some(&visible as &dyn Fn(&mut dyn FnMut(&[u8]))),
        );
        let next_line_start = source[line_start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| line_start + index + 1);
        let Some(next_line_start) = next_line_start else {
            break;
        };
        line_start = next_line_start;
        line_number += 1;
    }
}

/// The excerpt of the `text_length` bytes at `text` that marks
/// `start..end`, for a host that renders a panic the native companion
/// library reports at a site of its own (Decision 0148 section 23): the
/// lines the native report shows under `Where`. Written to `out` as native
/// 64-bit words: the gutter width, then per line its number, the marker's
/// offset and width, and the length of its visible text followed by that
/// text. Writes what fits in `capacity` bytes and returns the full length.
///
/// # Safety
/// `text` addresses `text_length` readable bytes, and `out` is null or
/// addresses `capacity` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_source_excerpt(
    text: *const u8,
    text_length: usize,
    start: usize,
    end: usize,
    out: *mut u8,
    capacity: usize,
) -> usize {
    let source = if text.is_null() || text_length == 0 {
        &[][..]
    } else {
        core::slice::from_raw_parts(text, text_length)
    };
    // Every byte counts toward the length; those that fit are written.
    let mut length = 0;
    let mut put = |bytes: &[u8]| {
        if !out.is_null() && length < capacity {
            let fits = bytes.len().min(capacity - length);
            ptr::copy_nonoverlapping(bytes.as_ptr(), out.add(length), fits);
        }
        length += bytes.len();
    };
    put(&(excerpt_gutter(source, end) as u64).to_ne_bytes());
    excerpt_lines(source, start, end, |line, offset, width, visible| {
        let mut text_length = 0;
        if let Some(visible) = visible {
            visible(&mut |bytes| text_length += bytes.len());
        }
        for word in [line, offset, width, text_length] {
            put(&(word as u64).to_ne_bytes());
        }
        if let Some(visible) = visible {
            visible(&mut |bytes| put(bytes));
        }
    });
    length
}

unsafe fn source_line(source: *const u8, source_length: usize, offset: usize) -> usize {
    if source.is_null() || source_length == 0 {
        return 1;
    }
    let source = core::slice::from_raw_parts(source, source_length);
    1 + source[..offset.min(source.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
}

fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

unsafe fn write_usize(value: usize) {
    let mut buffer = [0_u8; 20];
    let (start, length) = unsigned_decimal(value as u64, &mut buffer);
    write_panic_fragment(&buffer[start..start + length]);
}

/// Allocates an immutable runtime string from an explicit byte range.
///
/// # Safety
/// `bytes` must be readable for `byte_length` bytes and contain valid UTF-8.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_from_utf8(
    bytes: *const u8,
    byte_length: usize,
) -> *mut DrStringV1 {
    let string = allocate_string(byte_length);
    if byte_length != 0 {
        ptr::copy_nonoverlapping(bytes, string_bytes_mut(string), byte_length);
    }
    string
}

pub(crate) unsafe fn allocate_string(byte_length: usize) -> *mut DrStringV1 {
    allocate_string_with_frame(ptr::null(), byte_length)
}

pub(crate) unsafe fn allocate_string_with_frame(
    frame: *const DrStackFrameV3,
    byte_length: usize,
) -> *mut DrStringV1 {
    let total = STRING_HEADER_SIZE
        .checked_add(byte_length)
        .unwrap_or_else(|| panic_catalogued(frame, b"P1205"));
    let string = allocate(total).cast::<DrStringV1>();
    if string.is_null() {
        panic_catalogued(frame, b"P1205");
    }
    ptr::write(
        string,
        DrStringV1 {
            references: 1,
            byte_length,
        },
    );
    string
}

pub(crate) unsafe fn string_equal(left: *const DrStringV1, right: *const DrStringV1) -> bool {
    if left == right {
        return true;
    }
    if left.is_null() || right.is_null() || (*left).byte_length != (*right).byte_length {
        return false;
    }
    bytes_equal(string_bytes(left), string_bytes(right), (*left).byte_length)
}

/// Compares `length` bytes. Short texts, which most keys are, take two loads
/// from each side.
///
/// # Safety
/// Both pointers must be valid for reads of `length` bytes.
unsafe fn bytes_equal(left: *const u8, right: *const u8, length: usize) -> bool {
    unsafe fn ends_equal<T: Copy + PartialEq>(
        left: *const u8,
        right: *const u8,
        length: usize,
    ) -> bool {
        let last = length - mem::size_of::<T>();
        left.cast::<T>().read_unaligned() == right.cast::<T>().read_unaligned()
            && left.add(last).cast::<T>().read_unaligned()
                == right.add(last).cast::<T>().read_unaligned()
    }
    match length {
        0 => true,
        1 => *left == *right,
        2..=3 => ends_equal::<u16>(left, right, length),
        4..=7 => ends_equal::<u32>(left, right, length),
        8..=16 => ends_equal::<u64>(left, right, length),
        _ => {
            core::slice::from_raw_parts(left, length) == core::slice::from_raw_parts(right, length)
        }
    }
}

/// Retains one owned reference.
///
/// # Safety
/// `string` must be null or a live doria-rt string.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_retain(string: *mut DrStringV1) -> *mut DrStringV1 {
    if !string.is_null() && (*string).references != IMMORTAL_STRING_REFERENCES {
        (*string).references = (*string)
            .references
            .checked_add(1)
            .unwrap_or_else(|| runtime_invariant_panic());
    }
    string
}

/// Releases one owned reference and frees the final reference.
///
/// # Safety
/// `string` must be null or a live owned doria-rt string reference.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_release(string: *mut DrStringV1) {
    if string.is_null() {
        return;
    }
    let references = (*string).references;
    if references == IMMORTAL_STRING_REFERENCES {
        return;
    }
    if references == 0 {
        runtime_invariant_panic();
    }
    if references == 1 {
        deallocate(string.cast::<u8>());
    } else {
        (*string).references = references - 1;
    }
}

/// Concatenates two borrowed strings into a new owned string.
///
/// # Safety
/// Both pointers must identify live doria-rt strings.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_concat(
    left: *const DrStringV1,
    right: *const DrStringV1,
) -> *mut DrStringV1 {
    let length = (*left)
        .byte_length
        .checked_add((*right).byte_length)
        .unwrap_or_else(|| string_result_too_large());
    let result = allocate_string(length);
    ptr::copy_nonoverlapping(
        string_bytes(left),
        string_bytes_mut(result),
        (*left).byte_length,
    );
    ptr::copy_nonoverlapping(
        string_bytes(right),
        string_bytes_mut(result).add((*left).byte_length),
        (*right).byte_length,
    );
    result
}

/// Returns -1, 0, or 1 using unsigned byte-lexicographic ordering.
///
/// # Safety
/// Both pointers must identify live doria-rt strings.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_compare(
    left: *const DrStringV1,
    right: *const DrStringV1,
) -> i32 {
    let common = core::cmp::min((*left).byte_length, (*right).byte_length);
    for index in 0..common {
        let left_byte = *string_bytes(left).add(index);
        let right_byte = *string_bytes(right).add(index);
        if left_byte < right_byte {
            return -1;
        }
        if left_byte > right_byte {
            return 1;
        }
    }
    match (*left).byte_length.cmp(&(*right).byte_length) {
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Greater => 1,
    }
}

/// Compares two nullable runtime strings for value equality.
///
/// # Safety
/// Each pointer must be null or identify a live doria-rt string.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_nullable_string_equal(
    left: *const DrStringV1,
    right: *const DrStringV1,
) -> u8 {
    if left.is_null() || right.is_null() {
        return u8::from(left == right);
    }
    u8::from(dr_v1_string_compare(left, right) == 0)
}

#[no_mangle]
/// Returns the explicit byte pointer for a live string.
///
/// # Safety
/// `string` must identify a live doria-rt string for the duration of byte access.
pub unsafe extern "C" fn dr_v1_string_data(string: *const DrStringV1) -> *const u8 {
    string_bytes(string)
}

#[no_mangle]
/// Returns the explicit byte length for a live string.
///
/// # Safety
/// `string` must identify a live doria-rt string.
pub unsafe extern "C" fn dr_v1_string_length(string: *const DrStringV1) -> usize {
    dr_v1_string_byte_length(string)
}

#[no_mangle]
/// Returns the exact UTF-8 byte length for a live string.
///
/// # Safety
/// `string` must identify a live doria-rt string.
pub unsafe extern "C" fn dr_v1_string_byte_length(string: *const DrStringV1) -> usize {
    (*string).byte_length
}

#[no_mangle]
/// Computes the primitive Hashable result over exact UTF-8 bytes.
///
/// # Safety
/// `string` must identify a live doria-rt string.
pub unsafe extern "C" fn dr_v1_string_hash(string: *const DrStringV1) -> u64 {
    core::slice::from_raw_parts(string_bytes(string), (*string).byte_length)
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
}

#[no_mangle]
/// Writes a borrowed string to stdout without adding a newline.
///
/// # Safety
/// `string` must identify a live doria-rt string and `current_frame` must be null or a valid frame chain.
pub unsafe extern "C" fn dr_v2_write_string_stdout(
    current_frame: *const DrStackFrameV3,
    string: *const DrStringV1,
) {
    dr_v2_write_stdout(current_frame, string_bytes(string), (*string).byte_length)
}

/// Writes a borrowed string to stderr without adding a newline.
///
/// # Safety
/// `string` must identify a live runtime string and `current_frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_write_string_stderr(
    current_frame: *const DrStackFrameV3,
    string: *const DrStringV1,
) {
    match write_standard_stream(
        StandardStream::Stderr,
        string_bytes(string),
        (*string).byte_length,
    ) {
        WriteOutcome::Success => return,
        WriteOutcome::BrokenPipe => exit_process(0),
        WriteOutcome::OtherFailure(_) => {}
    }
    panic_catalogued(current_frame, b"P1407");
}

#[no_mangle]
/// Creates an owned string containing canonical signed decimal display text.
///
/// # Safety
/// The returned owned reference must eventually be released on a normal execution path.
pub unsafe extern "C" fn dr_v1_string_from_i64(value: i64) -> *mut DrStringV1 {
    let mut buffer = [0_u8; 20];
    let (start, length) = signed_decimal(value, &mut buffer);
    dr_v1_string_from_utf8(buffer.as_ptr().add(start), length)
}

#[no_mangle]
/// Creates an owned string containing canonical unsigned decimal display text.
///
/// # Safety
/// The returned owned reference must eventually be released on a normal execution path.
pub unsafe extern "C" fn dr_v1_string_from_u64(value: u64) -> *mut DrStringV1 {
    let mut buffer = [0_u8; 20];
    let (start, length) = unsigned_decimal(value, &mut buffer);
    dr_v1_string_from_utf8(buffer.as_ptr().add(start), length)
}

#[no_mangle]
/// Creates an owned string containing canonical binary32 display text.
///
/// # Safety
/// The returned owned reference must eventually be released on a normal execution path.
pub unsafe extern "C" fn dr_v1_string_from_f32(value: f32) -> *mut DrStringV1 {
    float_string_f32(value)
}

#[no_mangle]
/// Creates an owned string containing canonical binary64 display text.
///
/// # Safety
/// The returned owned reference must eventually be released on a normal execution path.
pub unsafe extern "C" fn dr_v1_string_from_f64(value: f64) -> *mut DrStringV1 {
    float_string_f64(value)
}

#[no_mangle]
/// Creates an owned string containing `true` or `false`.
///
/// # Safety
/// The returned owned reference must eventually be released on a normal execution path.
pub unsafe extern "C" fn dr_v1_string_from_bool(value: u8) -> *mut DrStringV1 {
    let bytes: &[u8] = if value == 0 { b"false" } else { b"true" };
    dr_v1_string_from_utf8(bytes.as_ptr(), bytes.len())
}

const FORMAT_LEFT_ALIGN: u8 = 1;
const FORMAT_ZERO_PAD: u8 = 2;
const FORMAT_DECIMAL: u8 = 1;
const FORMAT_HEX_LOWER: u8 = 2;
const FORMAT_HEX_UPPER: u8 = 3;
const FORMAT_OCTAL: u8 = 4;
const FORMAT_BINARY: u8 = 5;

/// Applies Stage 17 byte-counted width to a borrowed string.
///
/// # Safety
/// `value` must identify a live runtime string.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_format_string(
    value: *const DrStringV1,
    width: u32,
    flags: u8,
) -> *mut DrStringV1 {
    padded_string(
        string_bytes(value),
        (*value).byte_length,
        width,
        flags,
        false,
    )
}

/// Formats a signed integer using a validated Stage 17 integer conversion.
///
/// # Safety
/// `conversion`, `bit_width`, and flags must come from validated MIR.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_format_i64(
    value: i64,
    bit_width: u8,
    conversion: u8,
    width: u32,
    flags: u8,
) -> *mut DrStringV1 {
    let mut buffer = [0_u8; 65];
    let (start, length) = if conversion == FORMAT_DECIMAL {
        signed_decimal(
            value,
            (&mut buffer[..20]).try_into().expect("20-byte prefix"),
        )
    } else {
        let mask = if bit_width == 64 {
            u64::MAX
        } else {
            (1_u64 << bit_width) - 1
        };
        unsigned_base((value as u64) & mask, conversion, &mut buffer)
    };
    padded_string(
        buffer.as_ptr().add(start),
        length,
        width,
        flags,
        value < 0 && conversion == FORMAT_DECIMAL,
    )
}

/// Formats an unsigned integer using a validated Stage 17 integer conversion.
///
/// # Safety
/// `conversion` and flags must come from validated MIR.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_format_u64(
    value: u64,
    conversion: u8,
    width: u32,
    flags: u8,
) -> *mut DrStringV1 {
    let mut buffer = [0_u8; 65];
    let (start, length) = if conversion == FORMAT_DECIMAL {
        let mut decimal = [0_u8; 20];
        let result = unsigned_decimal(value, &mut decimal);
        let start = buffer.len() - result.1;
        buffer[start..].copy_from_slice(&decimal[result.0..]);
        (start, result.1)
    } else {
        unsigned_base(value, conversion, &mut buffer)
    };
    padded_string(buffer.as_ptr().add(start), length, width, flags, false)
}

/// Formats a binary32 value with validated fixed precision and width.
///
/// # Safety
/// Precision and flags must come from validated MIR.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_format_f32(
    value: f32,
    precision: u32,
    width: u32,
    flags: u8,
) -> *mut DrStringV1 {
    format_fixed_float(
        value as f64,
        value.is_sign_negative(),
        precision,
        width,
        flags,
    )
}

/// Formats a binary64 value with validated fixed precision and width.
///
/// # Safety
/// Precision and flags must come from validated MIR.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_format_f64(
    value: f64,
    precision: u32,
    width: u32,
    flags: u8,
) -> *mut DrStringV1 {
    format_fixed_float(value, value.is_sign_negative(), precision, width, flags)
}

/// A finite binary64 value is a multiple of 2^-1074, so its decimal expansion
/// ends within this many fraction digits. Every later digit is zero.
const FIXED_FLOAT_EXACT_FRACTION_DIGITS: usize = 1074;

/// The longest text of a finite binary64 magnitude at that precision: 309
/// integer digits, the point, and the exact fraction digits.
const FIXED_FLOAT_DIGIT_CAPACITY: usize = 309 + 1 + FIXED_FLOAT_EXACT_FRACTION_DIGITS;

struct FixedFloatDigits {
    bytes: [u8; FIXED_FLOAT_DIGIT_CAPACITY],
    length: usize,
}

impl core::fmt::Write for FixedFloatDigits {
    fn write_str(&mut self, value: &str) -> core::fmt::Result {
        let end = self
            .length
            .checked_add(value.len())
            .filter(|end| *end <= self.bytes.len())
            .ok_or(core::fmt::Error)?;
        self.bytes[self.length..end].copy_from_slice(value.as_bytes());
        self.length = end;
        Ok(())
    }
}

/// `%f` rounds the exact value to the requested fraction digits, ties to even
/// (Decision 0074). The digits come from the same core formatter the MIR
/// interpreter uses, so the two cannot disagree: scaling by a power of ten in
/// floating point first would round once before the digits are chosen.
unsafe fn format_fixed_float(
    value: f64,
    negative: bool,
    precision: u32,
    width: u32,
    flags: u8,
) -> *mut DrStringV1 {
    use core::fmt::Write as _;

    if value.is_nan() {
        return padded_string(b"NaN".as_ptr(), 3, width, flags, false);
    }
    if value == f64::INFINITY {
        return padded_string(b"Infinity".as_ptr(), 8, width, flags, false);
    }
    if value == f64::NEG_INFINITY {
        return padded_string(b"-Infinity".as_ptr(), 9, width, flags, true);
    }
    let precision = precision as usize;
    let exact = precision.min(FIXED_FLOAT_EXACT_FRACTION_DIGITS);
    let magnitude = value.abs();
    let mut digits = FixedFloatDigits {
        bytes: [0; FIXED_FLOAT_DIGIT_CAPACITY],
        length: 0,
    };
    if write!(digits, "{magnitude:.exact$}").is_err() {
        runtime_invariant_panic();
    }
    let sign_length = usize::from(negative);
    let zeros = precision - exact;
    let length = sign_length
        .checked_add(digits.length)
        .and_then(|length| length.checked_add(zeros))
        .unwrap_or_else(|| string_result_too_large());
    let raw = allocate_string(length);
    if negative {
        *string_bytes_mut(raw) = b'-';
    }
    ptr::copy_nonoverlapping(
        digits.bytes.as_ptr(),
        string_bytes_mut(raw).add(sign_length),
        digits.length,
    );
    ptr::write_bytes(
        string_bytes_mut(raw).add(sign_length + digits.length),
        b'0',
        zeros,
    );
    let padded = padded_string(string_bytes(raw), length, width, flags, negative);
    dr_v1_string_release(raw);
    padded
}

unsafe fn padded_string(
    bytes: *const u8,
    length: usize,
    width: u32,
    flags: u8,
    negative_decimal: bool,
) -> *mut DrStringV1 {
    let width = width as usize;
    if width <= length {
        return dr_v1_string_from_utf8(bytes, length);
    }
    let result = allocate_string(width);
    let padding = width - length;
    let left = flags & FORMAT_LEFT_ALIGN != 0;
    let zero = flags & FORMAT_ZERO_PAD != 0 && !left;
    if left {
        ptr::copy_nonoverlapping(bytes, string_bytes_mut(result), length);
        ptr::write_bytes(string_bytes_mut(result).add(length), b' ', padding);
    } else if zero && negative_decimal {
        *string_bytes_mut(result) = b'-';
        ptr::write_bytes(string_bytes_mut(result).add(1), b'0', padding);
        ptr::copy_nonoverlapping(
            bytes.add(1),
            string_bytes_mut(result).add(1 + padding),
            length - 1,
        );
    } else {
        ptr::write_bytes(
            string_bytes_mut(result),
            if zero { b'0' } else { b' ' },
            padding,
        );
        ptr::copy_nonoverlapping(bytes, string_bytes_mut(result).add(padding), length);
    }
    result
}

fn unsigned_base(mut value: u64, conversion: u8, buffer: &mut [u8; 65]) -> (usize, usize) {
    let radix = match conversion {
        FORMAT_HEX_LOWER | FORMAT_HEX_UPPER => 16,
        FORMAT_OCTAL => 8,
        FORMAT_BINARY => 2,
        _ => 10,
    };
    let uppercase = conversion == FORMAT_HEX_UPPER;
    let mut cursor = buffer.len();
    loop {
        cursor -= 1;
        let digit = (value % radix) as u8;
        buffer[cursor] = match digit {
            0..=9 => b'0' + digit,
            _ if uppercase => b'A' + digit - 10,
            _ => b'a' + digit - 10,
        };
        value /= radix;
        if value == 0 {
            break;
        }
    }
    (cursor, buffer.len() - cursor)
}

unsafe fn float_string_f32(value: f32) -> *mut DrStringV1 {
    if value.is_nan() {
        return string_from_static(b"NaN");
    }
    if value == f32::INFINITY {
        return string_from_static(b"Infinity");
    }
    if value == f32::NEG_INFINITY {
        return string_from_static(b"-Infinity");
    }
    if value == 0.0 {
        return string_from_static(if value.is_sign_negative() {
            b"-0"
        } else {
            b"0"
        });
    }
    let mut buffer = ryu::Buffer::new();
    let text = buffer.format_finite(value);
    dr_v1_string_from_utf8(text.as_ptr(), text.len())
}

unsafe fn float_string_f64(value: f64) -> *mut DrStringV1 {
    if value.is_nan() {
        return string_from_static(b"NaN");
    }
    if value == f64::INFINITY {
        return string_from_static(b"Infinity");
    }
    if value == f64::NEG_INFINITY {
        return string_from_static(b"-Infinity");
    }
    if value == 0.0 {
        return string_from_static(if value.is_sign_negative() {
            b"-0"
        } else {
            b"0"
        });
    }
    let mut buffer = ryu::Buffer::new();
    let text = buffer.format_finite(value);
    dr_v1_string_from_utf8(text.as_ptr(), text.len())
}

unsafe fn string_from_static(bytes: &[u8]) -> *mut DrStringV1 {
    dr_v1_string_from_utf8(bytes.as_ptr(), bytes.len())
}

fn signed_decimal(value: i64, buffer: &mut [u8; 20]) -> (usize, usize) {
    let negative = value < 0;
    let magnitude = value.unsigned_abs();
    let (mut start, mut length) = unsigned_decimal(magnitude, buffer);
    if negative {
        start -= 1;
        buffer[start] = b'-';
        length += 1;
    }
    (start, length)
}

fn unsigned_decimal(mut value: u64, buffer: &mut [u8; 20]) -> (usize, usize) {
    let mut cursor = buffer.len();
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    (cursor, buffer.len() - cursor)
}

pub(crate) unsafe fn string_bytes(string: *const DrStringV1) -> *const u8 {
    string.cast::<u8>().add(STRING_HEADER_SIZE)
}

pub(crate) unsafe fn string_bytes_mut(string: *mut DrStringV1) -> *mut u8 {
    string.cast::<u8>().add(STRING_HEADER_SIZE)
}

/// Parses `text` as a base-10 64-bit signed integer, ignoring surrounding ASCII
/// whitespace. Writes `1` to `found` and returns the value reinterpreted as a
/// `u64` word on success; writes `0` and returns `0` when the text is not a valid
/// `int` (including out-of-range values and non-UTF-8 bytes).
///
/// # Safety
/// `text` must be null or a valid `DrStringV1` pointer; `found` must be writable.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_int_parse(text: *const DrStringV1, found: *mut u8) -> u64 {
    *found = 0;
    if text.is_null() {
        return 0;
    }
    let bytes = core::slice::from_raw_parts(string_bytes(text), (*text).byte_length);
    let Ok(text) = core::str::from_utf8(bytes) else {
        return 0;
    };
    match text.trim().parse::<i64>() {
        Ok(value) => {
            *found = 1;
            value as u64
        }
        Err(_) => 0,
    }
}

/// Parses `text` as a 64-bit float, ignoring surrounding ASCII whitespace. Writes
/// `1` to `found` and returns the IEEE-754 bit pattern on success; writes `0` and
/// returns `0` when the text is not a valid `float` (including non-UTF-8 bytes).
///
/// # Safety
/// `text` must be null or a valid `DrStringV1` pointer; `found` must be writable.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_float_parse(text: *const DrStringV1, found: *mut u8) -> u64 {
    *found = 0;
    if text.is_null() {
        return 0;
    }
    let bytes = core::slice::from_raw_parts(string_bytes(text), (*text).byte_length);
    let Ok(text) = core::str::from_utf8(bytes) else {
        return 0;
    };
    match text.trim().parse::<f64>() {
        Ok(value) => {
            *found = 1;
            value.to_bits()
        }
        Err(_) => 0,
    }
}

unsafe fn string_result_too_large() -> ! {
    panic_catalogued(ptr::null(), b"P1205")
}

/// The runtime found its own state impossible. The report names the check
/// that failed, since nothing in the program's source can.
#[track_caller]
unsafe fn runtime_invariant_panic() -> ! {
    static mut NOTE: [u8; 192] = [0; 192];
    let location = core::panic::Location::caller();
    let note = &mut *ptr::addr_of_mut!(NOTE);
    let mut length = 0;
    let mut line = [0_u8; 10];
    let mut digits = line.len();
    let mut number = location.line();
    loop {
        digits -= 1;
        line[digits] = b'0' + (number % 10) as u8;
        number /= 10;
        if number == 0 {
            break;
        }
    }
    for part in [
        &b"A runtime check failed at "[..],
        location.file().as_bytes(),
        b":",
        &line[digits..],
        b". This is a defect in Doria, not in the program; please report it.",
    ] {
        let taken = part.len().min(note.len() - length);
        note[length..length + taken].copy_from_slice(&part[..taken]);
        length += taken;
    }
    dr_v2_panic_code(ptr::null(), b"P1001".as_ptr(), 5, note.as_ptr(), length)
}

#[cfg(test)]
std::thread_local! {
    static RUNTIME_ALLOCATION_PROBE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static RUNTIME_ALLOCATION_FAILURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn record_runtime_allocation() -> bool {
    RUNTIME_ALLOCATION_PROBE.with(|count| {
        if let Some(value) = count.get() {
            count.set(Some(value + 1));
        }
    });
    RUNTIME_ALLOCATION_FAILURE.with(|remaining| match remaining.get() {
        Some(0) => {
            remaining.set(None);
            true
        }
        Some(count) => {
            remaining.set(Some(count - 1));
            false
        }
        None => false,
    })
}

/// Fails exactly one allocation at the shared allocation owner. The scoped,
/// thread-local probe cannot affect another test or a production executable.
#[cfg(test)]
pub(crate) fn with_runtime_allocation_failure<R>(
    successful_allocations: usize,
    operation: impl FnOnce() -> R,
) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            RUNTIME_ALLOCATION_FAILURE.with(|remaining| remaining.set(None));
        }
    }
    RUNTIME_ALLOCATION_FAILURE.with(|remaining| {
        assert!(
            remaining.get().is_none(),
            "nested runtime allocation failure probe"
        );
        remaining.set(Some(successful_allocations));
    });
    let _reset = Reset;
    operation()
}

/// Counts this thread's calls to the real runtime allocation owner, including
/// direct malloc/HeapAlloc paths that bypass Rust's test allocator.
#[cfg(test)]
pub(crate) fn probe_runtime_allocations<R>(operation: impl FnOnce() -> R) -> (R, usize) {
    struct Probe;
    impl Drop for Probe {
        fn drop(&mut self) {
            RUNTIME_ALLOCATION_PROBE.with(|count| count.set(None));
        }
    }
    RUNTIME_ALLOCATION_PROBE.with(|count| {
        assert!(count.get().is_none(), "nested runtime allocation probe");
        count.set(Some(0));
    });
    let probe = Probe;
    let result = operation();
    let count = RUNTIME_ALLOCATION_PROBE.with(|count| count.get().unwrap());
    drop(probe);
    (result, count)
}

// malloc on GNU/Darwin and HeapAlloc guarantee at least two-word alignment on
// the supported platforms. Keep the class payload headerless and freeable by
// the same allocation owner rather than adding per-type aligned allocations.
const NATURAL_ALLOCATION_ALIGNMENT: usize = 2 * mem::size_of::<usize>();

#[cfg(unix)]
unsafe fn allocate(byte_length: usize) -> *mut u8 {
    #[cfg(test)]
    if record_runtime_allocation() {
        return ptr::null_mut();
    }
    malloc(byte_length).cast::<u8>()
}
/// Resizes a block, keeping its bytes up to the smaller size. A null block is
/// a new allocation. On failure the result is null and the block is unchanged.
#[cfg(unix)]
unsafe fn reallocate(memory: *mut u8, byte_length: usize) -> *mut u8 {
    #[cfg(test)]
    if record_runtime_allocation() {
        return ptr::null_mut();
    }
    realloc(memory.cast::<c_void>(), byte_length).cast::<u8>()
}
#[cfg(unix)]
unsafe fn deallocate(memory: *mut u8) {
    free(memory.cast::<c_void>());
}

#[cfg(windows)]
unsafe fn allocate(byte_length: usize) -> *mut u8 {
    #[cfg(test)]
    if record_runtime_allocation() {
        return ptr::null_mut();
    }
    HeapAlloc(GetProcessHeap(), 0, byte_length).cast::<u8>()
}
/// Resizes a block, keeping its bytes up to the smaller size. A null block is
/// a new allocation. On failure the result is null and the block is unchanged.
#[cfg(windows)]
unsafe fn reallocate(memory: *mut u8, byte_length: usize) -> *mut u8 {
    if memory.is_null() {
        return allocate(byte_length);
    }
    #[cfg(test)]
    if record_runtime_allocation() {
        return ptr::null_mut();
    }
    HeapReAlloc(GetProcessHeap(), 0, memory.cast::<c_void>(), byte_length).cast::<u8>()
}
#[cfg(windows)]
unsafe fn deallocate(memory: *mut u8) {
    let _ = HeapFree(GetProcessHeap(), 0, memory.cast::<c_void>());
}

#[cfg(not(any(unix, windows)))]
unsafe fn allocate(_byte_length: usize) -> *mut u8 {
    #[cfg(test)]
    let _ = record_runtime_allocation();
    ptr::null_mut()
}
#[cfg(not(any(unix, windows)))]
unsafe fn reallocate(_memory: *mut u8, byte_length: usize) -> *mut u8 {
    allocate(byte_length)
}
#[cfg(not(any(unix, windows)))]
unsafe fn deallocate(_memory: *mut u8) {}

unsafe fn write_panic_fragment(bytes: &[u8]) {
    write_panic_bytes(bytes.as_ptr(), bytes.len());
}

unsafe fn write_panic_bytes(bytes: *const u8, byte_length: usize) {
    // A panic message written to an alternate screen, or under a hidden
    // cursor in raw mode, is a message nobody reads.
    terminal::process_ending();
    // Panic diagnostics are best effort; their sink must not replace the fatal status.
    let _ = device_io::write_panic(bytes, byte_length);
}

unsafe fn write_standard_stream(
    stream: StandardStream,
    bytes: *const u8,
    byte_length: usize,
) -> WriteOutcome {
    device_io::write(stream, bytes, byte_length)
}

unsafe fn exit_process(status: i32) -> ! {
    abort_process(status)
}

#[cfg(unix)]
unsafe fn abort_process(status: i32) -> ! {
    terminal::process_ending();
    _exit(status)
}

#[cfg(windows)]
unsafe fn abort_process(status: i32) -> ! {
    terminal::process_ending();
    // The Windows form of `_exit`. `ExitProcess` would detach every DLL
    // first, and the C runtime's detach flushes what C code buffered, which
    // native code on Unix never writes. Ending the current process does not
    // return; `ExitProcess` only backs a failed call.
    TerminateProcess(GetCurrentProcess(), status as u32);
    ExitProcess(status as u32)
}

#[cfg(not(any(unix, windows)))]
unsafe fn abort_process(_status: i32) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(unix)]
extern "C" {
    fn getenv(name: *const u8) -> *const u8;
    fn _exit(status: i32) -> !;
    fn malloc(byte_length: usize) -> *mut c_void;
    fn realloc(memory: *mut c_void, byte_length: usize) -> *mut c_void;
    fn free(memory: *mut c_void);
}

#[cfg(windows)]
use win32::GetEnvironmentVariableA;

// Doria's Windows executables deliberately do not link the C runtime. Rust and ryu still lower
// memory operations, string scans, and floating-point use to these support symbols. The runtime
// owns the small subset they require, and only where the CRT is absent: the freestanding build,
// `all(not(test), panic = "abort")`, the same condition that makes the crate `no_std`. Every other
// build of this crate links `std` and therefore the CRT, whose definitions must win; that includes
// the crate's own test harness, which has the feature on by default. Exporting the replacements
// there overrode the CRT inside the test executable, and the `__CxxFrameHandler3` stub disabled
// every `catch_unwind` on MSVC. Hosted Rust binaries that depend on the freestanding build link the
// CRT too, and disable this feature through their dependency declaration so both providers can
// never define the same symbol. In builds that link the CRT the functions below stay ordinary Rust
// functions, so the harness can still test them.
#[cfg(all(
    windows,
    feature = "standalone-windows-support",
    not(test),
    panic = "abort"
))]
#[no_mangle]
pub static _fltused: i32 = 0;

// LLVM emits this MSVC stack-probe call when a generated x86-64 function reserves more than one
// page of stack. Probe each page before the function adjusts RSP so Windows can extend the stack's
// guard region. The MSVC convention passes the allocation size in RAX and preserves RAX and RCX.
#[cfg(all(
    windows,
    target_env = "msvc",
    target_arch = "x86_64",
    feature = "standalone-windows-support",
    not(test),
    panic = "abort"
))]
core::arch::global_asm!(
    r#"
    .text
    .def __chkstk; .scl 2; .type 32; .endef
    .globl __chkstk
    .p2align 4, 0x90
__chkstk:
    push rax
    push rcx
    cmp rax, 0x1000
    lea rcx, [rsp + 24]
    jb 2f
1:
    sub rcx, 0x1000
    test qword ptr [rcx], rcx
    sub rax, 0x1000
    cmp rax, 0x1000
    ja 1b
2:
    sub rcx, rax
    test qword ptr [rcx], rcx
    pop rcx
    pop rax
    ret
"#
);

/// Copies `count` bytes from `source` to the non-overlapping `destination`.
///
/// # Safety
///
/// `source` and `destination` must be valid for `count` bytes and must not overlap.
#[cfg(all(windows, feature = "standalone-windows-support"))]
#[cfg_attr(all(not(test), panic = "abort"), no_mangle)]
pub unsafe extern "C" fn memcpy(
    destination: *mut c_void,
    source: *const c_void,
    count: usize,
) -> *mut c_void {
    let destination_bytes = destination.cast::<u8>();
    let source_bytes = source.cast::<u8>();
    for index in 0..count {
        let byte = ptr::read_volatile(source_bytes.add(index));
        ptr::write_volatile(destination_bytes.add(index), byte);
    }
    destination
}

/// Copies `count` bytes from `source` to `destination`, including when they overlap.
///
/// # Safety
///
/// `source` and `destination` must be valid for `count` bytes.
#[cfg(all(windows, feature = "standalone-windows-support"))]
#[cfg_attr(all(not(test), panic = "abort"), no_mangle)]
pub unsafe extern "C" fn memmove(
    destination: *mut c_void,
    source: *const c_void,
    count: usize,
) -> *mut c_void {
    let destination_bytes = destination.cast::<u8>();
    let source_bytes = source.cast::<u8>();
    let destination_address = destination_bytes as usize;
    let source_address = source_bytes as usize;

    if destination_address <= source_address
        || destination_address.wrapping_sub(source_address) >= count
    {
        for index in 0..count {
            let byte = ptr::read_volatile(source_bytes.add(index));
            ptr::write_volatile(destination_bytes.add(index), byte);
        }
    } else {
        for index in (0..count).rev() {
            let byte = ptr::read_volatile(source_bytes.add(index));
            ptr::write_volatile(destination_bytes.add(index), byte);
        }
    }
    destination
}

/// Compares `count` bytes lexicographically as unsigned values.
///
/// # Safety
///
/// `left` and `right` must both be valid for reads of `count` bytes.
#[cfg(all(windows, feature = "standalone-windows-support"))]
#[cfg_attr(all(not(test), panic = "abort"), no_mangle)]
pub unsafe extern "C" fn memcmp(left: *const c_void, right: *const c_void, count: usize) -> i32 {
    let left = left.cast::<u8>();
    let right = right.cast::<u8>();
    for index in 0..count {
        let left_byte = ptr::read_volatile(left.add(index));
        let right_byte = ptr::read_volatile(right.add(index));
        if left_byte != right_byte {
            return i32::from(left_byte) - i32::from(right_byte);
        }
    }
    0
}

/// Returns the byte length of a null-terminated string.
///
/// # Safety
///
/// `value` must point to a readable null-terminated byte string.
#[cfg(all(windows, feature = "standalone-windows-support"))]
#[cfg_attr(all(not(test), panic = "abort"), no_mangle)]
pub unsafe extern "C" fn strlen(value: *const core::ffi::c_char) -> usize {
    let mut length = 0;
    while ptr::read_volatile(value.add(length)) != 0 {
        length += 1;
    }
    length
}

/// Returns the UTF-16 code-unit length of a null-terminated Windows wide string.
///
/// # Safety
///
/// `value` must point to a readable null-terminated UTF-16 code-unit sequence.
#[cfg(all(windows, feature = "standalone-windows-support"))]
#[cfg_attr(all(not(test), panic = "abort"), no_mangle)]
pub unsafe extern "C" fn wcslen(value: *const u16) -> usize {
    let mut length = 0;
    // Prevent the optimizer from replacing this support implementation with itself.
    while ptr::read_volatile(value.add(length)) != 0 {
        length += 1;
    }
    length
}

/// Lets Windows continue searching when precompiled `core` unwind metadata is inspected.
///
/// Doria's runtime is abort-only and never initiates SEH/C++ unwinding. The Rust-distributed
/// `core` archive can nevertheless reference the MSVC language-specific handler, while Doria
/// deliberately links without the CRT. Returning `ExceptionContinueSearch` preserves the
/// abort-only boundary if an unrelated structured exception reaches this metadata.
///
/// MSVC Rust uses this handler as the personality of every `catch_unwind`, so a binary that
/// can unwind must get the CRT's real one. That is why it is exported only from the
/// freestanding build: in the test harness this stub made every caught panic abort the process.
///
/// # Safety
///
/// This function may only be entered by the Windows exception dispatcher with its four native
/// dispatcher pointers. Doria code must never call it directly.
#[cfg(all(windows, target_env = "msvc", feature = "standalone-windows-support"))]
#[cfg_attr(all(not(test), panic = "abort"), no_mangle)]
#[allow(non_snake_case)] // The MSVC ABI names this handler.
pub unsafe extern "C" fn __CxxFrameHandler3(
    _exception_record: *mut c_void,
    _establisher_frame: *mut c_void,
    _context_record: *mut c_void,
    _dispatcher_context: *mut c_void,
) -> i32 {
    const EXCEPTION_CONTINUE_SEARCH: i32 = 1;
    EXCEPTION_CONTINUE_SEARCH
}

/// Fills `count` bytes at `destination` with the low byte of `value`.
///
/// # Safety
///
/// `destination` must be valid for writes of `count` bytes.
#[cfg(all(windows, feature = "standalone-windows-support"))]
#[cfg_attr(all(not(test), panic = "abort"), no_mangle)]
pub unsafe extern "C" fn memset(destination: *mut c_void, value: i32, count: usize) -> *mut c_void {
    let destination_bytes = destination.cast::<u8>();
    for index in 0..count {
        ptr::write_volatile(destination_bytes.add(index), value as u8);
    }
    destination
}

#[cfg(windows)]
use win32::{
    ExitProcess, GetCurrentProcess, GetProcessHeap, HeapAlloc, HeapFree, HeapReAlloc,
    TerminateProcess,
};

#[cfg(all(not(test), panic = "abort"))]
#[panic_handler]
fn rust_panic(_information: &core::panic::PanicInfo<'_>) -> ! {
    // A broken runtime invariant: still say so, never exit silently.
    unsafe { emergency_runtime_panic() }
}

#[cfg(all(not(test), panic = "abort"))]
#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[test]
    fn argument_free_successful_entry_uses_no_runtime_allocations() {
        unsafe extern "C" fn main_void(_frame: *const DrStackFrameV3) {
            crate::test_callback::guard(|| {})
        }
        unsafe extern "C" fn main_int(_frame: *const DrStackFrameV3) -> i64 {
            crate::test_callback::guard(|| 7)
        }
        unsafe extern "C" fn checked_void(
            _frame: *const DrStackFrameV3,
            _error: *mut DrInterfaceCarrierV1,
        ) -> u8 {
            crate::test_callback::guard(|| 0)
        }
        unsafe extern "C" fn checked_int(
            _frame: *const DrStackFrameV3,
            value: *mut i64,
            _error: *mut DrInterfaceCarrierV1,
        ) -> u8 {
            crate::test_callback::guard(|| {
                *value = 7;
                0
            })
        }
        let (statuses, allocations) = probe_runtime_allocations(|| unsafe {
            [
                dr_v2_main_void(main_void),
                dr_v2_main_int(main_int, ptr::null(), 0, ptr::null(), 0, 0, 0),
                dr_v3_main_checked_void(checked_void),
                dr_v3_main_checked_int(checked_int, ptr::null(), 0, ptr::null(), 0, 0, 0),
            ]
        });
        assert_eq!(statuses, [0, 7, 0, 7]);
        assert_eq!(allocations, 0);
    }

    std::thread_local! {
        static SHARED_PAYLOAD_DROPS: Cell<usize> = const { Cell::new(0) };
    }

    fn reset_shared_payload_drops() {
        SHARED_PAYLOAD_DROPS.set(0);
    }

    fn shared_payload_drops() -> usize {
        SHARED_PAYLOAD_DROPS.get()
    }

    #[test]
    fn io_error_progress_projection_preserves_nullable_signed_values() {
        #[repr(C)]
        struct Progress {
            present: usize,
            value: i64,
        }
        unsafe extern "C" fn unused_drop(_frame: *const DrStackFrameV3, _object: *mut u8) {
            crate::test_callback::guard(|| {})
        }
        let mut value = Progress {
            present: 0,
            value: 2048,
        };
        let mut descriptor = DrInterfaceVtableV1 {
            type_name: IO_ERROR_TYPE.as_ptr(),
            type_name_length: IO_ERROR_TYPE.len(),
            message_offset: 0,
            drop: unused_drop,
            class_size: mem::size_of::<Progress>(),
            origin_offset: 0,
            assertion_offsets: 0,
            assertion_magic: 0,
            class_descriptor: ptr::null(),
            interface_id: 0,
            io_transferred_byte_count_offset: 0,
            io_progress_magic: IO_ERROR_PROGRESS_DESCRIPTOR_MAGIC,
        };
        unsafe {
            assert_eq!(
                io_transferred_byte_count((&raw mut value).cast(), &descriptor),
                None
            );
            value.present = 1;
            for count in [0, 2048, -1, i64::MAX] {
                value.value = count;
                assert_eq!(
                    io_transferred_byte_count((&raw mut value).cast(), &descriptor),
                    Some(count)
                );
            }
            descriptor.io_progress_magic = 0;
            assert_eq!(
                io_transferred_byte_count((&raw mut value).cast(), &descriptor),
                None
            );
            descriptor.io_progress_magic = IO_ERROR_PROGRESS_DESCRIPTOR_MAGIC;
            descriptor.class_size = mem::size_of::<usize>();
            assert_eq!(
                io_transferred_byte_count((&raw mut value).cast(), &descriptor),
                None
            );
            descriptor.class_size = mem::size_of::<Progress>();
            descriptor.io_transferred_byte_count_offset = usize::MAX;
            assert_eq!(
                io_transferred_byte_count((&raw mut value).cast(), &descriptor),
                None
            );
        }
    }

    #[test]
    fn closure_environment_allocation_is_zeroed_aligned_and_null_safe_to_free() {
        unsafe {
            for alignment in [1, 2, 4, 8, 16, 32] {
                let environment = dr_v1_closure_environment_allocate(ptr::null(), 37, alignment);
                assert!(!environment.is_null());
                assert_eq!(environment.addr() % alignment, 0);
                assert!(core::slice::from_raw_parts(environment, 37)
                    .iter()
                    .all(|byte| *byte == 0));
                dr_v1_closure_environment_free(environment);
            }
            dr_v1_closure_environment_free(ptr::null_mut());
        }
    }

    #[test]
    fn unpublished_private_records_are_removed() {
        let path =
            std::env::temp_dir().join(format!("doria-private-record-{}", std::process::id(),));
        let path_bytes = path.to_string_lossy().as_bytes().to_vec();
        let _ = std::fs::remove_file(&path);

        unsafe {
            {
                let mut record = PrivateRecordWriter::begin(&path_bytes, b"header")
                    .expect("private record should start");
                assert!(record.append(b"partial"));
            }
            assert!(
                !path.exists(),
                "an unpublished record must not remain visible"
            );

            let record = PrivateRecordWriter::begin(&path_bytes, b"complete")
                .expect("private record should restart");
            assert!(record.publish());
        }
        assert_eq!(std::fs::read(&path).expect("published record"), b"complete");
        std::fs::remove_file(path).expect("fixture cleanup");
    }

    unsafe extern "C" fn drop_test_shared_payload(
        _current_frame: *const DrStackFrameV3,
        payload: *mut u8,
    ) {
        crate::test_callback::guard(|| {
            SHARED_PAYLOAD_DROPS.set(SHARED_PAYLOAD_DROPS.get() + 1);
            dr_v1_class_free(payload);
        })
    }

    unsafe fn bytes(string: *const DrStringV1) -> &'static [u8] {
        core::slice::from_raw_parts(dr_v1_string_data(string), dr_v1_string_length(string))
    }

    #[test]
    fn stack_frame_layout_matches_generated_code() {
        assert_eq!(
            core::mem::size_of::<DrStackFrameV3>(),
            2 * core::mem::size_of::<usize>() + 8
        );
        assert_eq!(
            core::mem::size_of::<DrCallableV1>(),
            8 * core::mem::size_of::<usize>()
        );
        assert_eq!(
            core::mem::align_of::<DrStackFrameV3>(),
            core::mem::align_of::<usize>()
        );
    }

    #[test]
    fn a_frame_reports_its_active_span_in_the_source() {
        // An active span can lie before the function's own, as a trait
        // member's does in a class declared later.
        for (function, active) in [(10..90, 20..25), (0..5, 0..5), (50..60, 3..9)] {
            let frame = DrStackFrameV3::for_test(b"f", b"p", b"", function, active.clone());
            // SAFETY: the test frame's record is live.
            let found = unsafe { frame.active_span_start()..frame.active_span_end() };
            assert_eq!(found, active);
        }
    }

    #[test]
    fn a_frame_that_lists_sites_reports_one_call_for_each() {
        let sites = [20 | 25 << 32, 40 | 48 << 32];
        let caller = DrStackFrameV3::for_test(b"caller", b"p", b"", 0..9, 3..4);
        // SAFETY: the caller's record is live.
        let shared = unsafe { caller.callable() };
        let callable = DrCallableV1 {
            active_sites: sites.as_ptr(),
            ..*shared
        };
        let word = 1_u64 | 2 << ACTIVE_SITE_BITS | 2 << (2 * ACTIVE_SITE_BITS);
        let frame = DrStackFrameV3 {
            parent: &caller,
            callable: &callable,
            active_start: word as u32,
            active_end: (word >> 32) as u32,
        };
        let mut spans = Vec::new();
        // SAFETY: both frames and their records are live.
        unsafe {
            let mut call = Activation::innermost(&frame);
            while !call.is_none() {
                spans.push(call.span());
                call = call.caller();
            }
        }
        assert_eq!(spans, [(20, 25), (40, 48), (40, 48), (3, 4)]);
    }

    #[test]
    fn runtime_fact_validation_requires_the_complete_catalogue_schema() {
        let status = DrRuntimeFactV2 {
            name: doria_diagnostic_catalogue::PROCESS_STATUS_FACT.as_ptr(),
            name_length: doria_diagnostic_catalogue::PROCESS_STATUS_FACT.len(),
            kind: RUNTIME_FACT_SIGNED,
            value: 126,
            value_length: 0,
        };
        unsafe {
            assert!(!runtime_facts_match(
                &[doria_diagnostic_catalogue::PROCESS_STATUS_FACT],
                ptr::null(),
                0
            ));
            assert!(runtime_facts_match(
                &[doria_diagnostic_catalogue::PROCESS_STATUS_FACT],
                &status,
                1
            ));
            assert!(!runtime_facts_match(&[], &status, 1));
        }
    }

    #[test]
    fn headerless_class_allocation_handles_empty_and_nonempty_payloads() {
        unsafe {
            for alignment in [1, 2, 4, 8, NATURAL_ALLOCATION_ALIGNMENT] {
                for size in [0, 1, 24, 64] {
                    let (payload, allocations) = probe_runtime_allocations(|| {
                        dr_v2_class_allocate(ptr::null(), size, alignment)
                    });
                    assert_eq!(allocations, 1);
                    assert!(!payload.is_null());
                    assert_eq!(payload.addr() % alignment, 0);
                    assert!(core::slice::from_raw_parts(payload, size.max(1))
                        .iter()
                        .all(|byte| *byte == 0));
                    ptr::write_bytes(payload, 0xa5, size.max(1));
                    dr_v1_class_free(payload);
                }
            }
        }
    }

    #[test]
    fn shared_control_drops_payload_once_and_outlives_it_for_weak_references() {
        unsafe {
            reset_shared_payload_drops();
            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let control = dr_v2_shared_create(ptr::null(), payload, drop_test_shared_payload);

            assert_eq!((*control).strong_references, 1);
            assert_eq!((*control).weak_references, 0);
            assert_eq!(dr_v1_shared_payload(control), payload);

            assert_eq!(dr_v2_shared_retain(ptr::null(), control), control);
            assert_eq!(dr_v2_shared_create_weak(ptr::null(), control), control);
            assert_eq!((*control).strong_references, 2);
            assert_eq!((*control).weak_references, 1);

            // Payload projection is a readonly pointer lookup. It must not
            // retain either ownership count or allocate an access claim.
            assert_eq!(dr_v1_shared_payload(control), payload);
            assert_eq!((*control).strong_references, 2);
            assert_eq!((*control).weak_references, 1);

            dr_v2_shared_release(ptr::null(), control);
            let acquired = dr_v2_shared_acquire(ptr::null(), control);
            assert_eq!(acquired, control);
            assert_eq!((*control).strong_references, 2);

            dr_v2_shared_release(ptr::null(), acquired);
            dr_v2_shared_release(ptr::null(), control);
            assert_eq!(shared_payload_drops(), 1);
            assert_eq!((*control).strong_references, 0);
            assert!((*control).drop_payload.is_none());
            assert!(dr_v2_shared_acquire(ptr::null(), control).is_null());

            dr_v1_shared_release_weak(control);
        }
    }

    /// Allocates a block the size of the control block at `payload`'s first
    /// word after releasing its last weak reference, and records whether the
    /// control block was still in use.
    fn release_own_weak_reference(
        payload: *mut u8,
        size: usize,
        release_weak: impl FnOnce(*mut u8),
    ) {
        unsafe {
            let control = *payload.cast::<*mut u8>();
            release_weak(control);
            let other = allocate(size);
            SHARED_PAYLOAD_DROPS.set(if other == control { usize::MAX } else { 1 });
            deallocate(other);
            dr_v1_class_free(payload);
        }
    }

    #[test]
    fn a_payload_can_release_the_last_weak_reference_to_itself() {
        unsafe extern "C" fn drop_readonly(_: *const DrStackFrameV3, payload: *mut u8) {
            crate::test_callback::guard(|| {
                release_own_weak_reference(
                    payload,
                    mem::size_of::<DrSharedControlV1>(),
                    |control| dr_v1_shared_release_weak(control.cast()),
                )
            })
        }
        unsafe extern "C" fn drop_writable(_: *const DrStackFrameV3, payload: *mut u8) {
            crate::test_callback::guard(|| {
                release_own_weak_reference(
                    payload,
                    mem::size_of::<DrWritableSharedControlV1>(),
                    |control| dr_v1_writable_shared_release_weak(control.cast()),
                )
            })
        }
        unsafe {
            reset_shared_payload_drops();
            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let control = dr_v2_shared_create(ptr::null(), payload, drop_readonly);
            *payload.cast::<*mut u8>() = control.cast();
            dr_v2_shared_create_weak(ptr::null(), control);
            dr_v2_shared_release(ptr::null(), control);
            assert_eq!(shared_payload_drops(), 1);

            reset_shared_payload_drops();
            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let control = dr_v2_writable_shared_create(ptr::null(), payload, drop_writable);
            *payload.cast::<*mut u8>() = control.cast();
            dr_v2_writable_shared_create_weak(ptr::null(), control);
            dr_v2_writable_shared_release(ptr::null(), control);
            assert_eq!(shared_payload_drops(), 1);
        }
    }

    #[test]
    fn weak_references_stop_at_the_count_limit() {
        const CHILD: &str = "DORIA_RT_TEST_WEAK_LIMIT";
        if let Ok(family) = std::env::var(CHILD) {
            unsafe {
                let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
                if family == "readonly" {
                    let control =
                        dr_v2_shared_create(ptr::null(), payload, drop_test_shared_payload);
                    (*control).weak_references = usize::MAX - 1;
                    dr_v2_shared_create_weak(ptr::null(), control);
                    assert_eq!((*control).weak_references, usize::MAX);
                    dr_v2_shared_create_weak(ptr::null(), control);
                } else {
                    let control = dr_v2_writable_shared_create(
                        ptr::null(),
                        payload,
                        drop_test_shared_payload,
                    );
                    (*control).weak_references = usize::MAX - 1;
                    dr_v2_writable_shared_create_weak(ptr::null(), control);
                    assert_eq!((*control).weak_references, usize::MAX);
                    dr_v2_writable_shared_create_weak(ptr::null(), control);
                }
            }
            unreachable!("the count limit ends the process");
        }
        for family in ["readonly", "writable"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::weak_references_stop_at_the_count_limit",
                    "--nocapture",
                ])
                .env(CHILD, family)
                .output()
                .unwrap();
            let stderr = std::string::String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(101), "{family}: {stderr}");
            assert!(stderr.contains("P1504"), "{family}: {stderr}");
        }
    }

    #[test]
    fn shared_control_layouts_keep_writable_access_state_out_of_readonly_allocations() {
        let word = core::mem::size_of::<usize>();
        assert_eq!(core::mem::size_of::<DrSharedControlV1>(), 5 * word);
        assert_eq!(core::mem::size_of::<DrWritableSharedControlV1>(), 7 * word);
        assert!(
            core::mem::size_of::<DrSharedControlV1>()
                < core::mem::size_of::<DrWritableSharedControlV1>()
        );
        assert_eq!(core::mem::size_of::<*mut DrWritableSharedControlV1>(), word);
    }

    #[test]
    fn shared_control_blocks_preserve_dynamic_class_descriptors() {
        unsafe {
            reset_shared_payload_drops();
            let descriptor = core::ptr::NonNull::<u8>::dangling().as_ptr();

            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let readonly =
                dr_v3_shared_create(ptr::null(), payload, descriptor, drop_test_shared_payload);
            assert_eq!(dr_v3_shared_payload_descriptor(readonly), descriptor);
            dr_v2_shared_release(ptr::null(), readonly);

            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let writable = dr_v3_writable_shared_create(
                ptr::null(),
                payload,
                descriptor,
                drop_test_shared_payload,
            );
            assert_eq!(
                dr_v3_writable_shared_payload_descriptor(writable),
                descriptor
            );
            dr_v2_writable_shared_release(ptr::null(), writable);

            assert_eq!(shared_payload_drops(), 2);
        }
    }

    #[test]
    fn writable_shared_control_tracks_ownership_access_and_payload_lifetime() {
        unsafe {
            reset_shared_payload_drops();
            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let control =
                dr_v2_writable_shared_create(ptr::null(), payload, drop_test_shared_payload);

            assert_eq!((*control).strong_references, 1);
            assert_eq!((*control).weak_references, 0);
            assert_eq!((*control).readonly_accesses, 0);
            assert!(!(*control).writable_access_active);

            assert_eq!(dr_v2_writable_shared_retain(ptr::null(), control), control);
            assert_eq!(
                dr_v2_writable_shared_create_weak(ptr::null(), control),
                control
            );
            assert_eq!((*control).strong_references, 2);
            assert_eq!((*control).weak_references, 1);

            let first = dr_v2_writable_shared_acquire_readonly_access(ptr::null(), control);
            let second = dr_v2_writable_shared_acquire_readonly_access(ptr::null(), control);
            assert_eq!(first, control);
            assert_eq!(second, control);
            assert_eq!((*control).strong_references, 4);
            assert_eq!((*control).readonly_accesses, 2);
            assert_eq!(dr_v1_writable_shared_readonly_payload(first), payload);

            dr_v2_writable_shared_release_readonly_access(ptr::null(), first);
            dr_v2_writable_shared_release_readonly_access(ptr::null(), second);
            assert_eq!((*control).strong_references, 2);
            assert_eq!((*control).readonly_accesses, 0);

            let writable = dr_v2_writable_shared_acquire_writable_access(ptr::null(), control);
            assert_eq!((*control).strong_references, 3);
            assert!((*control).writable_access_active);
            assert_eq!(dr_v1_writable_shared_writable_payload(writable), payload);
            dr_v2_writable_shared_release_writable_access(ptr::null(), writable);
            assert_eq!((*control).strong_references, 2);
            assert!(!(*control).writable_access_active);

            dr_v2_writable_shared_release(ptr::null(), control);
            let acquired = dr_v2_writable_shared_acquire(ptr::null(), control);
            assert_eq!(acquired, control);
            dr_v2_writable_shared_release(ptr::null(), acquired);
            dr_v2_writable_shared_release(ptr::null(), control);

            assert_eq!(shared_payload_drops(), 1);
            assert_eq!((*control).strong_references, 0);
            assert!((*control).drop_payload.is_none());
            assert!(dr_v2_writable_shared_acquire(ptr::null(), control).is_null());

            dr_v1_writable_shared_release_weak(control);
        }
    }

    #[test]
    fn writable_access_object_can_be_the_final_strong_owner() {
        unsafe {
            reset_shared_payload_drops();
            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let control =
                dr_v2_writable_shared_create(ptr::null(), payload, drop_test_shared_payload);
            let weak = dr_v2_writable_shared_create_weak(ptr::null(), control);
            let access = dr_v2_writable_shared_acquire_readonly_access(ptr::null(), control);

            dr_v2_writable_shared_release(ptr::null(), control);
            let acquired = dr_v2_writable_shared_acquire(ptr::null(), weak);
            assert_eq!(acquired, control);
            dr_v2_writable_shared_release(ptr::null(), acquired);
            assert_eq!(shared_payload_drops(), 0);

            dr_v2_writable_shared_release_readonly_access(ptr::null(), access);
            assert_eq!(shared_payload_drops(), 1);
            assert!(dr_v2_writable_shared_acquire(ptr::null(), weak).is_null());
            dr_v1_writable_shared_release_weak(weak);
        }
    }

    #[test]
    fn writable_shared_bookkeeping_stays_balanced_under_bounded_stress() {
        unsafe {
            reset_shared_payload_drops();
            let payload = dr_v2_class_allocate(ptr::null(), 8, 8);
            let control =
                dr_v2_writable_shared_create(ptr::null(), payload, drop_test_shared_payload);

            for _ in 0..64 {
                dr_v2_writable_shared_retain(ptr::null(), control);
                dr_v2_writable_shared_create_weak(ptr::null(), control);
            }
            for _ in 0..128 {
                dr_v2_writable_shared_acquire_readonly_access(ptr::null(), control);
            }
            assert_eq!((*control).strong_references, 193);
            assert_eq!((*control).weak_references, 64);
            assert_eq!((*control).readonly_accesses, 128);

            for _ in 0..128 {
                dr_v2_writable_shared_release_readonly_access(ptr::null(), control);
            }
            assert_eq!((*control).strong_references, 65);
            assert_eq!((*control).readonly_accesses, 0);

            for _ in 0..128 {
                let access = dr_v2_writable_shared_acquire_writable_access(ptr::null(), control);
                dr_v2_writable_shared_release_writable_access(ptr::null(), access);
            }
            assert_eq!((*control).strong_references, 65);
            assert!(!(*control).writable_access_active);

            for _ in 0..64 {
                let acquired = dr_v2_writable_shared_acquire(ptr::null(), control);
                assert_eq!(acquired, control);
                dr_v2_writable_shared_release(ptr::null(), acquired);
            }

            for _ in 0..65 {
                dr_v2_writable_shared_release(ptr::null(), control);
            }
            assert_eq!(shared_payload_drops(), 1);
            assert_eq!((*control).strong_references, 0);
            for _ in 0..64 {
                dr_v1_writable_shared_release_weak(control);
            }
        }
    }

    #[test]
    fn explicit_lengths_preserve_empty_embedded_nul_and_utf8() {
        unsafe {
            for expected in [b"".as_slice(), b"a\0b".as_slice(), "Dória".as_bytes()] {
                let string = dr_v1_string_from_utf8(expected.as_ptr(), expected.len());
                assert_eq!(bytes(string), expected);
                dr_v1_string_release(string);
            }
        }
    }

    #[test]
    fn runtime_source_markers_use_terminal_display_width() {
        for (text, expected) in [
            ("\t", 4),
            ("e\u{301}", 1),
            ("🙂", 2),
            ("界", 2),
            ("a\tb", 5),
            ("a\t👩‍💻\te\u{301}界", 11),
        ] {
            assert_eq!(
                source_excerpt::display_width_with_tabs(
                    text,
                    source_excerpt::TAB_WIDTH,
                    doria_unicode::grapheme_boundaries,
                    UnicodeWidthStr::width,
                ),
                expected
            );
        }
    }

    #[test]
    fn runtime_source_excerpts_window_late_markers_and_keep_unicode_clusters() {
        let text = format!("{}👩‍💻\te\u{301}界", "a".repeat(100));
        let start = text.find('👩').unwrap();
        let excerpt = SourceExcerpt::new(
            &text,
            Some((start, start + "👩‍💻".len())),
            source_excerpt::DEFAULT_TERMINAL_WIDTH,
            doria_unicode::grapheme_boundaries,
            UnicodeWidthStr::width,
        );
        let mut output = Vec::new();
        excerpt.write(|bytes| output.extend_from_slice(bytes));
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output, format!("…{}👩‍💻  e\u{301}界", "a".repeat(79)));
        assert_eq!((excerpt.marker_offset, excerpt.marker_width), (80, 2));
        assert!(
            output.width() <= source_excerpt::source_width(source_excerpt::DEFAULT_TERMINAL_WIDTH)
        );
    }

    #[test]
    fn retain_release_and_concat_preserve_immutable_values() {
        unsafe {
            let left = dr_v1_string_from_utf8(b"Dor".as_ptr(), 3);
            let retained = dr_v1_string_retain(left);
            let right = dr_v1_string_from_utf8(b"ia".as_ptr(), 2);
            let joined = dr_v1_string_concat(left, right);
            assert_eq!(bytes(joined), b"Doria");
            assert_eq!(dr_v1_string_compare(left, retained), 0);
            dr_v1_string_release(left);
            dr_v1_string_release(retained);
            dr_v1_string_release(right);
            dr_v1_string_release(joined);
        }
    }

    #[test]
    fn fixed_float_formatting_rounds_the_exact_value() {
        // 1.15 is stored just below 1.15, and 0.125 and 2.5 are exact ties.
        // 1e40 and the largest value have more integer digits than any
        // scaled integer could hold, and a precision past the 1074th fraction
        // digit adds only zeros.
        let largest = "179769313486231570814527423731704356798070567525844996598917476803157260780028538760589558632766878171540458953514382464234321326889464182768467546703537516986049910576551282076245490090389328944075868508455133942304583236903222948165808559332123348274797826204144723168738177180919299881250404026184124858368";
        unsafe {
            for (value, precision, width, flags, expected) in [
                (1.15, 1, 0, 0, "1.1".to_string()),
                (0.125, 2, 0, 0, "0.12".to_string()),
                (0.375, 2, 0, 0, "0.38".to_string()),
                (2.5, 0, 0, 0, "2".to_string()),
                (-0.0, 1, 0, 0, "-0.0".to_string()),
                (
                    1e40,
                    2,
                    0,
                    0,
                    "10000000000000000303786028427003666890752.00".to_string(),
                ),
                (
                    f64::MAX,
                    1080,
                    0,
                    0,
                    format!("{largest}.{}", "0".repeat(1080)),
                ),
                (0.5, 1080, 0, 0, format!("0.5{}", "0".repeat(1079))),
                (-1.5, 2, 8, FORMAT_ZERO_PAD, "-0001.50".to_string()),
                (1.5, 1, 6, FORMAT_LEFT_ALIGN, "1.5   ".to_string()),
            ] {
                let text = dr_v1_format_f64(value, precision, width, flags);
                assert_eq!(
                    core::str::from_utf8(bytes(text)).unwrap(),
                    expected,
                    "{value} at precision {precision}"
                );
                dr_v1_string_release(text);
            }
            let narrow = dr_v1_format_f32(0.1, 10, 0, 0);
            assert_eq!(bytes(narrow), b"0.1000000015");
            dr_v1_string_release(narrow);
        }
    }

    #[test]
    fn sequence_fill_copies_words_and_retains_each_string_slot() {
        unsafe {
            for (width, value) in [
                (1, 0xabu64),
                (2, 0xabcdu64),
                (4, 0xabcdef01u64),
                (8, 0xabcdef0123456789u64),
            ] {
                let words = dr_v2_collection_fill_word(ptr::null(), value, 3, 1, width);
                assert_eq!(dr_v1_collection_length(words), 3);
                for index in 0..3 {
                    assert_eq!(dr_v2_collection_value_at(ptr::null(), words, index), value);
                }
                dr_v1_collection_free(words);
            }

            let string = dr_v1_string_from_utf8(b"shared".as_ptr(), 6);
            let strings = dr_v2_collection_fill_string(ptr::null(), string, 3, 0);
            assert_eq!((*string).references, 4);
            for index in 0..3 {
                let slot =
                    dr_v2_collection_value_at(ptr::null(), strings, index) as *mut DrStringV1;
                assert_eq!(slot, string);
                dr_v1_string_release(slot);
            }
            assert_eq!((*string).references, 1);
            dr_v1_collection_free(strings);
            dr_v1_string_release(string);
        }
    }

    #[test]
    fn collection_removal_returns_exactly_one_owned_string_for_caller_cleanup() {
        unsafe {
            let first = dr_v1_string_from_utf8(b"blue".as_ptr(), 4);
            let second = dr_v1_string_from_utf8(b"green".as_ptr(), 5);
            let probe = dr_v1_string_from_utf8(b"blue".as_ptr(), 4);
            let collection = collection::new(0, false, false, 8);
            collection::push(collection, first as u64);
            collection::push(collection, second as u64);

            let mut removed = 0u64;
            let mut removed_present = 0u8;
            assert!(collection::remove_value(
                collection,
                probe as u64,
                true,
                collection::COMPARE_STRING,
                &mut removed,
                &mut removed_present,
            ));
            assert_eq!(removed as *mut DrStringV1, first);
            assert_eq!(removed_present, 1);
            assert_eq!((*first).references, 1);
            assert_eq!((*probe).references, 1, "the search probe is borrowed");
            assert_eq!(dr_v1_collection_length(collection), 1);
            assert_eq!(
                dr_v2_collection_value_at(ptr::null(), collection, 0) as *mut DrStringV1,
                second,
            );

            dr_v1_string_release(removed as *mut DrStringV1);
            dr_v1_string_release(probe);
            dr_v1_string_release(second);
            dr_v1_collection_free(collection);
        }
    }

    #[test]
    fn retain_and_release_leave_compile_time_strings_immortal() {
        unsafe {
            let mut string = DrStringV1 {
                references: IMMORTAL_STRING_REFERENCES,
                byte_length: 0,
            };
            let pointer = &mut string as *mut DrStringV1;
            assert_eq!(dr_v1_string_retain(pointer), pointer);
            assert_eq!(string.references, IMMORTAL_STRING_REFERENCES);
            dr_v1_string_release(pointer);
            assert_eq!(string.references, IMMORTAL_STRING_REFERENCES);
        }
    }

    #[test]
    fn canonical_primitive_display_is_exact() {
        unsafe {
            let cases = [
                (
                    dr_v1_string_from_i64(i64::MIN),
                    b"-9223372036854775808".as_slice(),
                ),
                (
                    dr_v1_string_from_u64(u64::MAX),
                    b"18446744073709551615".as_slice(),
                ),
                (dr_v1_string_from_bool(0), b"false".as_slice()),
                (dr_v1_string_from_bool(1), b"true".as_slice()),
                (dr_v1_string_from_f32(-0.0), b"-0".as_slice()),
                (dr_v1_string_from_f64(f64::NAN), b"NaN".as_slice()),
                (dr_v1_string_from_f64(f64::INFINITY), b"Infinity".as_slice()),
                (
                    dr_v1_string_from_f64(f64::NEG_INFINITY),
                    b"-Infinity".as_slice(),
                ),
            ];
            for (string, expected) in cases {
                assert_eq!(bytes(string), expected);
                dr_v1_string_release(string);
            }
        }
    }

    #[cfg(all(windows, feature = "standalone-windows-support"))]
    #[test]
    fn no_crt_memory_support_symbols_preserve_bytes_and_overlap() {
        unsafe {
            let source = [1_u8, 2, 3, 4];
            let mut copied = [0_u8; 4];
            memcpy(
                copied.as_mut_ptr().cast(),
                source.as_ptr().cast(),
                source.len(),
            );
            assert_eq!(copied, source);

            memset(copied.as_mut_ptr().cast(), 0xab, copied.len());
            assert_eq!(copied, [0xab; 4]);

            let mut moved = [1_u8, 2, 3, 4, 5];
            memmove(moved.as_mut_ptr().add(1).cast(), moved.as_ptr().cast(), 4);
            assert_eq!(moved, [1, 1, 2, 3, 4]);

            memmove(moved.as_mut_ptr().cast(), moved.as_ptr().add(1).cast(), 4);
            assert_eq!(moved, [1, 2, 3, 4, 4]);

            assert_eq!(memcmp(b"abc".as_ptr().cast(), b"abc".as_ptr().cast(), 3), 0);
            assert!(memcmp(b"abc".as_ptr().cast(), b"abd".as_ptr().cast(), 3) < 0);
            assert!(memcmp(b"abe".as_ptr().cast(), b"abd".as_ptr().cast(), 3) > 0);
            assert_eq!(strlen(c"".as_ptr()), 0);
            assert_eq!(strlen(c"doria".as_ptr()), 5);

            assert_eq!(wcslen([0_u16].as_ptr()), 0);
            assert_eq!(wcslen([0x0041_u16, 0x65e5, 0xd83d, 0xde00, 0].as_ptr()), 4);
            assert_eq!(wcslen([0x0041_u16, 0, 0x0042, 0].as_ptr()), 1);
            assert_eq!(wcslen([0xd800_u16, 0].as_ptr()), 1);

            #[cfg(target_env = "msvc")]
            assert_eq!(
                __CxxFrameHandler3(
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
                1
            );
        }
    }
}
