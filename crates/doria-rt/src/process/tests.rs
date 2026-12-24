use super::{Capture, READ_SPACE};

unsafe fn feed(capture: &mut Capture, bytes: &[u8]) {
    let mut scratch = [0u8; READ_SPACE];
    let mut rest = bytes;
    while !rest.is_empty() {
        let (space, length) = capture.space(core::ptr::null(), &mut scratch);
        let count = rest.len().min(length);
        core::ptr::copy_nonoverlapping(rest.as_ptr(), space, count);
        capture.filled(count);
        rest = &rest[count..];
    }
}

#[test]
fn captures_keep_at_most_their_limit_and_report_dropped_bytes() {
    unsafe {
        let mut capture = Capture::new();
        capture.limit = 5;
        feed(&mut capture, b"abc");
        feed(&mut capture, b"de");
        assert!(!capture.truncated);
        feed(&mut capture, b"f");
        assert!(capture.truncated);
        assert_eq!(capture.length, 5);
        assert_eq!(core::slice::from_raw_parts(capture.data, 5), b"abcde");
        let mut empty = Capture::new();
        empty.filled(0);
        assert!(!empty.truncated);
        feed(&mut empty, b"x");
        assert!(empty.truncated);
        assert!(empty.data.is_null());
    }
}

#[test]
fn captures_keep_every_byte_while_their_storage_grows() {
    unsafe {
        let bytes: Vec<u8> = (0..5 * READ_SPACE + 7).map(|index| index as u8).collect();
        let mut capture = Capture::new();
        capture.limit = bytes.len();
        for part in bytes.chunks(4097) {
            feed(&mut capture, part);
        }
        assert!(!capture.truncated);
        assert_eq!(capture.capacity, bytes.len());
        assert_eq!(
            core::slice::from_raw_parts(capture.data, capture.length),
            bytes
        );
    }
}
