use doria_diagnostic_catalogue::{
    BYTE_BUFFER_LENGTH_FACT, BYTE_REGION_OFFSET_FACT, BYTE_REGION_REQUESTED_LENGTH_FACT,
};

use crate::{
    bytes, collection, dr_v2_panic_code_with_facts, dr_v2_panic_index_out_of_bounds, DrBytesV1,
    DrRuntimeFactV2, DrStackFrameV2, RUNTIME_FACT_SIGNED, RUNTIME_FACT_UNSIGNED,
};

fn checked_offset(source_length: usize, offset: i64, length: i64) -> Option<usize> {
    let offset = usize::try_from(offset).ok()?;
    let length = usize::try_from(length).ok()?;
    (offset <= source_length && length <= source_length - offset).then_some(offset)
}

/// Where a range named by a PHP host starts, or `None` when it leaves its owner.
fn host_range_start(
    has_base: bool,
    capacity: usize,
    offset: usize,
    length: usize,
) -> Option<usize> {
    (has_base && offset <= capacity && length <= capacity - offset).then_some(offset)
}

/// Forms the address of a range a PHP host names by its owner's base, the
/// owner's capacity, and an offset and length.
///
/// PHP cannot form an interior address without allocating an FFI object for
/// each call. Its transfers therefore pass the owner's one cached base and
/// plain integers, and this function checks the range and forms the address.
/// An empty range has no address, which every transfer entry point permits.
///
/// # Safety
/// `base` must be null or address live storage for `capacity` bytes. The
/// generated code holds the owner, and its loan, for the whole native call.
pub(crate) unsafe fn host_range(
    base: *mut u8,
    capacity: usize,
    offset: usize,
    length: usize,
) -> *mut u8 {
    if length == 0 {
        return core::ptr::null_mut();
    }
    match host_range_start(!base.is_null(), capacity, offset, length) {
        Some(start) => base.add(start),
        None => crate::runtime_invariant_panic(),
    }
}

/// `copyFrom` and `copyWithin` for a PHP host, naming both ranges as
/// `host_range` does. The ranges may overlap.
///
/// # Safety
/// Each base must be null or address live storage for its capacity. The
/// generated code holds both owners and their loans for this call.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_host_byte_range_copy(
    destination: *mut u8,
    destination_capacity: usize,
    destination_offset: usize,
    source: *const u8,
    source_capacity: usize,
    source_offset: usize,
    count: usize,
) {
    if count != 0 {
        let from = host_range(source.cast_mut(), source_capacity, source_offset, count);
        let to = host_range(destination, destination_capacity, destination_offset, count);
        core::ptr::copy(from.cast_const(), to, count);
    }
}

/// Forms a bounded borrow without allocating storage or retaining the owner.
/// The compiler carries the returned pointer together with the requested length.
///
/// # Safety
/// `bytes` must remain live for the region's full lifetime. Generated ownership
/// proofs must enforce readonly or exclusive writable access to its storage.
/// `frame` must be null or a valid generated frame chain.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_bytes_region(
    frame: *const DrStackFrameV2,
    bytes: *const DrBytesV1,
    offset: i64,
    length: i64,
) -> *mut u8 {
    dr_v2_byte_region_subregion(
        frame,
        bytes::data(bytes).cast_mut(),
        bytes::length(bytes),
        offset,
        length,
    )
}

/// Narrows a region using subtraction-based bounds checks, without overflow.
///
/// # Safety
/// `data` must describe live storage for `source_length` bytes, or may be null
/// when that length is zero. The compiler must preserve the source loan for the
/// returned region and enforce its access mode. `frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_byte_region_subregion(
    frame: *const DrStackFrameV2,
    data: *mut u8,
    source_length: usize,
    offset: i64,
    length: i64,
) -> *mut u8 {
    let Some(offset) = checked_offset(source_length, offset, length) else {
        region_panic(frame, b"P1304", source_length, offset, length);
    };
    // Null is permitted only for empty storage. Avoid even zero-offset pointer
    // arithmetic on it; nonempty sources may also form an empty end region.
    if offset == 0 {
        data
    } else {
        data.add(offset)
    }
}

/// # Safety
/// The pointer/length pair must be a live compiler-proven readonly byte borrow.
/// `frame` must be null or a valid generated frame chain.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_byte_region_get(
    frame: *const DrStackFrameV2,
    data: *const u8,
    length: usize,
    index: i64,
) -> u8 {
    let Some(index) = checked_offset(length, index, 1) else {
        dr_v2_panic_index_out_of_bounds(frame, b"P1301".as_ptr(), 5, index, length);
    };
    *data.add(index)
}

/// # Safety
/// The pointer/length pair must be a live compiler-proven exclusive byte borrow.
/// `frame` must be null or a valid generated frame chain.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_byte_region_set(
    frame: *const DrStackFrameV2,
    data: *mut u8,
    length: usize,
    index: i64,
    value: u8,
) {
    let Some(index) = checked_offset(length, index, 1) else {
        dr_v2_panic_index_out_of_bounds(frame, b"P1301".as_ptr(), 5, index, length);
    };
    *data.add(index) = value;
}

/// `WritableByteRegion::copyFrom`: copies the leading bytes of the source
/// region into the destination and returns the count, the smaller length.
/// Overlap is impossible under the borrow rules; memmove keeps it defined.
///
/// # Safety
/// Each pointer/length pair must be a live compiler-proven byte borrow, the
/// destination exclusive. A pointer may be null only when its length is zero.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_byte_region_copy(
    destination: *mut u8,
    destination_length: usize,
    source: *const u8,
    source_length: usize,
) -> usize {
    let count = destination_length.min(source_length);
    if count != 0 {
        core::ptr::copy(source, destination, count);
    }
    count
}

/// `WritableByteRegion::copyWithin`: moves `length` bytes from `offset` to
/// `destination` inside one region. The source range is checked first, then
/// the destination range, each with the subregion panic (P1304). The ranges
/// may overlap; the move is a memmove.
///
/// # Safety
/// The pointer/length pair must be a live compiler-proven exclusive byte
/// borrow (null only when empty). `frame` must be null or a valid frame chain.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_byte_region_copy_within(
    frame: *const DrStackFrameV2,
    data: *mut u8,
    region_length: usize,
    offset: i64,
    length: i64,
    destination: i64,
) {
    let Some(from) = checked_offset(region_length, offset, length) else {
        region_panic(frame, b"P1304", region_length, offset, length);
    };
    let Some(to) = checked_offset(region_length, destination, length) else {
        region_panic(frame, b"P1304", region_length, destination, length);
    };
    let count = length as usize;
    if count != 0 {
        core::ptr::copy(data.add(from), data.add(to), count);
    }
}

unsafe fn region_panic(
    frame: *const DrStackFrameV2,
    code: &[u8; 5],
    source_length: usize,
    offset: i64,
    length: i64,
) -> ! {
    let facts = [
        DrRuntimeFactV2 {
            name: BYTE_REGION_OFFSET_FACT.as_ptr(),
            name_length: BYTE_REGION_OFFSET_FACT.len(),
            kind: RUNTIME_FACT_SIGNED,
            value: offset as u64,
            value_length: 0,
        },
        DrRuntimeFactV2 {
            name: BYTE_REGION_REQUESTED_LENGTH_FACT.as_ptr(),
            name_length: BYTE_REGION_REQUESTED_LENGTH_FACT.len(),
            kind: RUNTIME_FACT_SIGNED,
            value: length as u64,
            value_length: 0,
        },
        DrRuntimeFactV2 {
            name: BYTE_BUFFER_LENGTH_FACT.as_ptr(),
            name_length: BYTE_BUFFER_LENGTH_FACT.len(),
            kind: RUNTIME_FACT_UNSIGNED,
            value: source_length as u64,
            value_length: 0,
        },
    ];
    dr_v2_panic_code_with_facts(
        frame,
        code.as_ptr(),
        5,
        core::ptr::null(),
        0,
        facts.as_ptr(),
        facts.len(),
    );
}

/// A readonly typed array region over `length` elements of `collection`
/// from `offset` (Decision 0148 section 8): the address of its first
/// element. Bounds count elements; failure is P1305. An empty array may
/// have no storage, so its region's address may be null.
///
/// # Safety
///
/// `collection` is a live typed array and `frame` the caller's frame.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_array_region(
    frame: *const DrStackFrameV2,
    collection: *const collection::DrCollectionV1,
    offset: i64,
    length: i64,
) -> *mut u8 {
    let storage = collection::element_storage(collection);
    array_region(
        frame,
        storage,
        collection::length(collection),
        offset,
        length,
    )
}

/// `dr_v2_array_region` for a writable region.
///
/// # Safety
///
/// `collection` is a live typed array the region borrows exclusively, and
/// `frame` the caller's frame.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_writable_array_region(
    frame: *const DrStackFrameV2,
    collection: *mut collection::DrCollectionV1,
    offset: i64,
    length: i64,
) -> *mut u8 {
    let storage = collection::writable_element_storage(collection);
    array_region(
        frame,
        storage,
        collection::length(collection),
        offset,
        length,
    )
}

unsafe fn array_region(
    frame: *const DrStackFrameV2,
    (data, stride): (*mut u8, usize),
    source_length: usize,
    offset: i64,
    length: i64,
) -> *mut u8 {
    dr_v2_array_region_subregion(frame, data, source_length, offset, length, stride)
}

/// A subregion of a typed array region of `source_length` elements of
/// `stride` bytes at `data`.
///
/// # Safety
///
/// `data` addresses `source_length` elements of `stride` bytes.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_array_region_subregion(
    frame: *const DrStackFrameV2,
    data: *mut u8,
    source_length: usize,
    offset: i64,
    length: i64,
    stride: usize,
) -> *mut u8 {
    let Some(offset) = checked_offset(source_length, offset, length) else {
        region_panic(frame, b"P1305", source_length, offset, length);
    };
    if offset == 0 {
        data
    } else {
        data.add(offset * stride)
    }
}

/// Writes into `view` the header of the typed array whose elements are the
/// region's: `length` elements at `data`. The element operations of `T[]`
/// take that header, so a region reads, borrows and replaces an element
/// exactly as the array does, and an index the region has no element for
/// panics as `T[]` indexing does (P1310). `value_width` is the element's
/// scalar transport width, or zero for an element stored by address.
///
/// Generated code may describe the elements once, over no elements, and
/// then store the address, length and capacity of each use.
///
/// # Safety
///
/// `view` is writable storage for one collection header. `data` addresses
/// `length` elements of the described layout for as long as the header is
/// used, and nothing frees, grows or drops the header.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_array_region_view(
    view: *mut collection::DrCollectionV1,
    data: *mut u8,
    length: usize,
    value_width: u8,
    value_size: usize,
    value_alignment: usize,
    value_nullable: u8,
) {
    view.write(collection::element_view(
        data,
        length,
        value_width,
        value_size,
        value_alignment,
        value_nullable != 0,
    ));
}

/// `copyFrom` between typed array regions of trivially copied elements:
/// copies the leading elements and returns their count, the smaller of the
/// two lengths.
///
/// # Safety
///
/// Each pointer addresses its length in elements of `stride` bytes.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_array_region_copy(
    destination: *mut u8,
    destination_length: usize,
    source: *const u8,
    source_length: usize,
    stride: usize,
) -> usize {
    let count = destination_length.min(source_length);
    if count != 0 {
        core::ptr::copy(source, destination, count * stride);
    }
    count
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_ranges_stay_inside_their_owner() {
        use super::host_range_start as start;
        assert_eq!(start(true, 8, 0, 8), Some(0));
        assert_eq!(start(true, 8, 3, 5), Some(3));
        assert_eq!(start(true, 8, 8, 1), None);
        assert_eq!(start(true, 8, 3, 6), None);
        assert_eq!(start(true, 8, usize::MAX, 1), None);
        assert_eq!(start(true, 8, 1, usize::MAX), None);
        assert_eq!(start(false, 8, 0, 1), None);
    }

    #[test]
    fn host_ranges_form_interior_addresses_and_copy_overlaps() {
        let mut bytes = *b"abcdef";
        let base = bytes.as_mut_ptr();
        unsafe {
            assert_eq!(super::host_range(base, 6, 2, 3), base.add(2));
            assert!(super::host_range(base, 6, 6, 0).is_null());
            assert!(super::host_range(core::ptr::null_mut(), 0, 0, 0).is_null());
            super::dr_v1_host_byte_range_copy(base, 6, 1, base.cast_const(), 6, 0, 5);
        }
        assert_eq!(&bytes, b"aabcde");
        unsafe { super::dr_v1_host_byte_range_copy(base, 6, 0, base.cast_const(), 6, 1, 5) };
        assert_eq!(&bytes, b"abcdee");
    }

    use core::ptr;

    use super::*;

    #[test]
    fn bounds_include_empty_end_and_reject_negative_or_overflowing_ranges() {
        for source in 0..32 {
            for offset in -1..=33 {
                for length in -1..=33 {
                    let valid = offset >= 0 && length >= 0 && offset + length <= source as i64;
                    assert_eq!(checked_offset(source, offset, length).is_some(), valid);
                }
            }
        }
        assert_eq!(checked_offset(0, 0, 0), Some(0));
        assert_eq!(checked_offset(1, i64::MAX, i64::MAX), None);
        assert_eq!(checked_offset(1, i64::MIN, 0), None);
        assert_eq!(checked_offset(1, 0, i64::MIN), None);
        if usize::BITS >= 64 {
            assert_eq!(
                checked_offset(i64::MAX as usize, i64::MAX, 0),
                Some(i64::MAX as usize)
            );
            assert_eq!(checked_offset(i64::MAX as usize, i64::MAX, 1), None);
        }
    }

    #[test]
    fn regions_and_subregions_reuse_the_original_storage() {
        unsafe {
            let owner = bytes::zeroed(8);
            let region = dr_v2_bytes_region(ptr::null(), owner, 2, 4);
            assert_eq!(region, bytes::data(owner).add(2).cast_mut());
            dr_v2_byte_region_set(ptr::null(), region, 4, 1, 255);
            assert_eq!(bytes::get(ptr::null(), owner, 3), 255);
            let subregion = dr_v2_byte_region_subregion(ptr::null(), region, 4, 1, 2);
            assert_eq!(dr_v2_byte_region_get(ptr::null(), subregion, 2, 0), 255);
            dr_v2_byte_region_set(ptr::null(), subregion, 2, 1, 42);
            assert_eq!(bytes::get(ptr::null(), owner, 4), 42);
            let end = dr_v2_byte_region_subregion(ptr::null(), region, 4, 4, 0);
            assert_eq!(end, region.add(4));
            bytes::free(owner);
        }
    }

    #[test]
    fn empty_storage_and_nested_empty_regions_never_offset_a_null_pointer() {
        unsafe {
            let owner = bytes::zeroed(0);
            let region = dr_v2_bytes_region(ptr::null(), owner, 0, 0);
            assert!(region.is_null());
            assert!(dr_v2_byte_region_subregion(ptr::null(), region, 0, 0, 0).is_null());
            bytes::free(owner);
        }
    }
}
