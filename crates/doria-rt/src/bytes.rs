use core::mem;
use core::ptr;

use crate::{allocate, byte_region, deallocate, dr_v2_panic_code, DrStackFrameV3};

#[repr(C)]
pub struct DrBytesV1 {
    length: usize,
    data: *mut u8,
}

pub const DR_BYTES_LENGTH_OFFSET: usize = core::mem::offset_of!(DrBytesV1, length);
pub const DR_BYTES_DATA_OFFSET: usize = core::mem::offset_of!(DrBytesV1, data);

pub unsafe fn copy(source: *const u8, length: usize) -> *mut DrBytesV1 {
    let data = allocate_data(length);
    if length != 0 {
        ptr::copy_nonoverlapping(source, data, length);
    }
    allocate_header(data, length)
}

pub unsafe fn zeroed(length: usize) -> *mut DrBytesV1 {
    let data = allocate_data(length);
    if length != 0 {
        ptr::write_bytes(data, 0, length);
    }
    allocate_header(data, length)
}

pub unsafe fn from_owned(data: *mut u8, length: usize) -> *mut DrBytesV1 {
    allocate_header(data, length)
}

unsafe fn allocate_header(data: *mut u8, length: usize) -> *mut DrBytesV1 {
    let bytes = allocate(mem::size_of::<DrBytesV1>()).cast::<DrBytesV1>();
    if bytes.is_null() {
        if !data.is_null() {
            deallocate(data);
        }
        bytes_panic(b"P1302");
    }
    ptr::write(bytes, DrBytesV1 { length, data });
    bytes
}

unsafe fn allocate_data(length: usize) -> *mut u8 {
    if length == 0 {
        return ptr::null_mut();
    }
    let data = allocate(length);
    if data.is_null() {
        bytes_panic(b"P1302");
    }
    data
}

pub unsafe fn free(bytes: *mut DrBytesV1) {
    if bytes.is_null() {
        return;
    }
    if !(*bytes).data.is_null() {
        deallocate((*bytes).data);
    }
    deallocate(bytes.cast());
}

pub unsafe fn length(bytes: *const DrBytesV1) -> usize {
    (*bytes).length
}

pub unsafe fn data(bytes: *const DrBytesV1) -> *const u8 {
    (*bytes).data
}

/// The buffer as a slice. Empty buffers may have no allocation, and a null
/// data pointer is not a valid slice even for length zero.
pub unsafe fn contents<'a>(bytes: *const DrBytesV1) -> &'a [u8] {
    match (*bytes).length {
        0 => &[],
        length => core::slice::from_raw_parts((*bytes).data, length),
    }
}

/// The place of the first line feed from `start` on, or `end` when there is
/// none before it. Panics with P1304 when the buffer has no such bytes.
///
/// # Safety
/// `bytes` must be a live byte buffer, and `frame` null or a valid frame chain.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_bytes_line_end(
    frame: *const DrStackFrameV3,
    bytes: *const DrBytesV1,
    start: i64,
    end: i64,
) -> i64 {
    let length = end.saturating_sub(start);
    let data = byte_region::dr_v2_bytes_region(frame, bytes, start, length);
    if length == 0 {
        return end;
    }
    let part = core::slice::from_raw_parts(data, length as usize);
    doria_unicode::find_byte(part, b'\n').map_or(end, |place| start + place as i64)
}

pub unsafe fn get(frame: *const DrStackFrameV3, bytes: *const DrBytesV1, index: usize) -> u8 {
    byte_region::dr_v2_byte_region_get(frame, (*bytes).data, (*bytes).length, index as i64)
}

pub unsafe fn set(frame: *const DrStackFrameV3, bytes: *mut DrBytesV1, index: usize, value: u8) {
    byte_region::dr_v2_byte_region_set(frame, (*bytes).data, (*bytes).length, index as i64, value)
}

pub unsafe fn equal(left: *const DrBytesV1, right: *const DrBytesV1) -> bool {
    if (*left).length != (*right).length {
        return false;
    }
    let length = (*left).length;
    if length == 0 {
        return true;
    }
    core::slice::from_raw_parts((*left).data, length)
        == core::slice::from_raw_parts((*right).data, length)
}

fn bytes_panic(code: &'static [u8]) -> ! {
    unsafe { dr_v2_panic_code(ptr::null(), code.as_ptr(), code.len(), ptr::null(), 0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_buffers_copy_mutate_and_compare_by_value() {
        unsafe {
            let source = [0, 128, 255];
            let left = copy(source.as_ptr(), source.len());
            let right = copy(source.as_ptr(), source.len());
            assert_eq!(length(left), 3);
            assert_eq!(get(ptr::null(), left, 1), 128);
            assert!(equal(left, right));

            set(ptr::null(), left, 1, 42);
            assert_eq!(get(ptr::null(), left, 1), 42);
            assert!(!equal(left, right));
            assert_eq!(source[1], 128, "construction must copy the source");

            free(left);
            free(right);
        }
    }

    #[test]
    fn line_ends_are_found_in_every_part_of_a_buffer() {
        unsafe {
            let mut source = [b'x'; 40];
            source[33] = b'\n';
            source[39] = b'\n';
            let bytes = copy(source.as_ptr(), source.len());
            for start in 0..=40 {
                for end in start..=40 {
                    let expected = (start..end).find(|at| source[*at] == b'\n').unwrap_or(end);
                    let found = dr_v2_bytes_line_end(ptr::null(), bytes, start as i64, end as i64);
                    assert_eq!(found, expected as i64);
                }
            }
            free(bytes);
        }
    }

    #[test]
    fn empty_byte_buffers_have_value_equality() {
        unsafe {
            let left = copy(ptr::null(), 0);
            let right = copy(ptr::null(), 0);
            assert_eq!(length(left), 0);
            assert!(equal(left, right));
            free(left);
            free(right);
        }
    }

    #[test]
    fn allocated_byte_buffers_are_zeroed_and_independently_owned() {
        unsafe {
            let empty = zeroed(0);
            assert_eq!(length(empty), 0);
            free(empty);

            let left = zeroed(8193);
            let right = zeroed(8193);
            assert_eq!(length(left), 8193);
            for index in 0..8193 {
                assert_eq!(get(ptr::null(), left, index), 0);
            }
            assert!(equal(left, right));
            set(ptr::null(), left, 8192, 255);
            assert_eq!(get(ptr::null(), right, 8192), 0);
            assert!(!equal(left, right));
            free(right);
            free(left);
        }
    }
}
