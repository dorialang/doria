use core::mem;
use core::ptr;
use core::{fmt, fmt::Write};

use doria_unicode::{CaseMapping, PadSide, StringError, TrimMode};

use crate::{
    allocate, allocate_string_with_frame, bytes, collection, deallocate, dr_v1_string_retain,
    dr_v2_panic_code, dr_v2_panic_signed_fact, dr_v2_panic_string_padding_empty, string_bytes_mut,
    DrBytesV1, DrCollectionV1, DrStackFrameV3, DrStringV1,
};

unsafe fn text<'a>(value: *const DrStringV1) -> &'a str {
    let bytes = core::slice::from_raw_parts(
        crate::dr_v1_string_data(value),
        crate::dr_v1_string_byte_length(value),
    );
    core::str::from_utf8_unchecked(bytes)
}

unsafe fn panic_error(frame: *const DrStackFrameV3, error: StringError) -> ! {
    let code = match error {
        StringError::SliceLengthNegative => b"P1201",
        StringError::PaddingLengthNegative => b"P1202",
        StringError::PaddingTextEmpty => b"P1203",
        StringError::RepetitionCountNegative => b"P1204",
        StringError::ResultTooLarge => b"P1205",
    };
    let message = error.panic_message().as_bytes();
    dr_v2_panic_code(
        frame,
        code.as_ptr(),
        code.len(),
        message.as_ptr(),
        message.len(),
    )
}

unsafe fn new_result(frame: *const DrStackFrameV3, byte_length: usize) -> *mut DrStringV1 {
    allocate_string_with_frame(frame, byte_length)
}

unsafe fn copy_range(
    frame: *const DrStackFrameV3,
    source: &str,
    range: core::ops::Range<usize>,
) -> *mut DrStringV1 {
    let source = &source.as_bytes()[range];
    let result = new_result(frame, source.len());
    if !source.is_empty() {
        ptr::copy_nonoverlapping(source.as_ptr(), string_bytes_mut(result), source.len());
    }
    result
}

const ASSERTION_PRESENTATION_LIMIT: usize = 4096;
const ASSERTION_TRUNCATION_MARKER: &[u8] = b"...<truncated>";

const fn assertion_escape_length(byte: u8) -> usize {
    match byte {
        b'\"' | b'\\' | b'\n' | b'\r' | b'\t' => 2,
        0..=0x1f | 0x7f => 6,
        _ => 1,
    }
}

unsafe fn write_assertion_escape(output: *mut u8, byte: u8) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    match byte {
        b'\"' | b'\\' => {
            output.write(b'\\');
            output.add(1).write(byte);
            2
        }
        b'\n' => {
            output.write(b'\\');
            output.add(1).write(b'n');
            2
        }
        b'\r' => {
            output.write(b'\\');
            output.add(1).write(b'r');
            2
        }
        b'\t' => {
            output.write(b'\\');
            output.add(1).write(b't');
            2
        }
        0..=0x1f | 0x7f => {
            ptr::copy_nonoverlapping(b"\\u00".as_ptr(), output, 4);
            output.add(4).write(HEX[usize::from(byte >> 4)]);
            output.add(5).write(HEX[usize::from(byte & 0x0f)]);
            6
        }
        _ => {
            output.write(byte);
            1
        }
    }
}

/// Produces the compiler-owned bounded quoted presentation used only on a
/// failed assertion edge. The source string is borrowed and unchanged.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_string_assertion_quote(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    let source = text(value).as_bytes();
    let escaped_length = source.iter().fold(0usize, |length, byte| {
        length.saturating_add(assertion_escape_length(*byte))
    });
    let truncated = escaped_length.saturating_add(2) > ASSERTION_PRESENTATION_LIMIT;
    let content_limit = if truncated {
        ASSERTION_PRESENTATION_LIMIT - 2 - ASSERTION_TRUNCATION_MARKER.len()
    } else {
        escaped_length
    };
    let mut consumed = 0usize;
    let mut content_length = 0usize;
    while consumed < source.len() {
        let byte = source[consumed];
        let unit_length = if byte < 0x80 {
            assertion_escape_length(byte)
        } else {
            let width = if byte < 0xe0 {
                2
            } else if byte < 0xf0 {
                3
            } else {
                4
            };
            if content_length.saturating_add(width) > content_limit {
                break;
            }
            content_length += width;
            consumed += width;
            continue;
        };
        if content_length.saturating_add(unit_length) > content_limit {
            break;
        }
        content_length += unit_length;
        consumed += 1;
    }
    let result_length = 2
        + content_length
        + if truncated {
            ASSERTION_TRUNCATION_MARKER.len()
        } else {
            0
        };
    let result = new_result(frame, result_length);
    let output = string_bytes_mut(result);
    output.write(b'\"');
    let mut source_index = 0usize;
    let mut output_index = 1usize;
    while source_index < consumed {
        let byte = source[source_index];
        if byte < 0x80 {
            output_index += write_assertion_escape(output.add(output_index), byte);
            source_index += 1;
        } else {
            let width = if byte < 0xe0 {
                2
            } else if byte < 0xf0 {
                3
            } else {
                4
            };
            ptr::copy_nonoverlapping(
                source.as_ptr().add(source_index),
                output.add(output_index),
                width,
            );
            source_index += width;
            output_index += width;
        }
    }
    if truncated {
        ptr::copy_nonoverlapping(
            ASSERTION_TRUNCATION_MARKER.as_ptr(),
            output.add(output_index),
            ASSERTION_TRUNCATION_MARKER.len(),
        );
        output_index += ASSERTION_TRUNCATION_MARKER.len();
    }
    output.add(output_index).write(b'\"');
    result
}

struct AssertionBuffer {
    bytes: [u8; ASSERTION_PRESENTATION_LIMIT],
    length: usize,
    truncated: bool,
}

impl AssertionBuffer {
    const fn new() -> Self {
        Self {
            bytes: [0; ASSERTION_PRESENTATION_LIMIT],
            length: 0,
            truncated: false,
        }
    }

    unsafe fn finish(mut self, frame: *const DrStackFrameV3) -> *mut DrStringV1 {
        if self.truncated {
            self.length = self
                .length
                .min(ASSERTION_PRESENTATION_LIMIT - ASSERTION_TRUNCATION_MARKER.len());
            let marker_start = self.length;
            let marker_end = marker_start + ASSERTION_TRUNCATION_MARKER.len();
            self.bytes[marker_start..marker_end].copy_from_slice(ASSERTION_TRUNCATION_MARKER);
            self.length += ASSERTION_TRUNCATION_MARKER.len();
        }
        let result = new_result(frame, self.length);
        if self.length != 0 {
            ptr::copy_nonoverlapping(self.bytes.as_ptr(), string_bytes_mut(result), self.length);
        }
        result
    }
}

impl fmt::Write for AssertionBuffer {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self.truncated {
            return Ok(());
        }
        let available = ASSERTION_PRESENTATION_LIMIT
            .saturating_sub(ASSERTION_TRUNCATION_MARKER.len())
            .saturating_sub(self.length);
        if value.len() <= available {
            self.bytes[self.length..self.length + value.len()].copy_from_slice(value.as_bytes());
            self.length += value.len();
            return Ok(());
        }
        let mut accepted = available.min(value.len());
        while !value.is_char_boundary(accepted) {
            accepted -= 1;
        }
        self.bytes[self.length..self.length + accepted]
            .copy_from_slice(&value.as_bytes()[..accepted]);
        self.length += accepted;
        self.truncated = true;
        Ok(())
    }
}

fn write_assertion_escaped(buffer: &mut AssertionBuffer, value: &str) {
    for character in value.chars() {
        match character {
            '"' => {
                let _ = buffer.write_str("\\\"");
            }
            '\\' => {
                let _ = buffer.write_str("\\\\");
            }
            '\n' => {
                let _ = buffer.write_str("\\n");
            }
            '\r' => {
                let _ = buffer.write_str("\\r");
            }
            '\t' => {
                let _ = buffer.write_str("\\t");
            }
            character if character.is_control() => {
                let _ = write!(buffer, "\\u{:04x}", u32::from(character));
            }
            character => {
                let _ = buffer.write_char(character);
            }
        }
    }
}

fn write_assertion_quoted(buffer: &mut AssertionBuffer, value: &str) {
    let _ = buffer.write_char('"');
    write_assertion_escaped(buffer, value);
    let _ = buffer.write_char('"');
}

fn first_differing_grapheme(actual: &str, expected: &str, suffix: bool) -> usize {
    let actual_count = doria_unicode::grapheme_count(actual);
    let expected_count = doria_unicode::grapheme_count(expected);
    let common = actual_count.min(expected_count);
    let actual_skip = if suffix { actual_count - common } else { 0 };
    let expected_skip = if suffix { expected_count - common } else { 0 };
    let mut actual_boundaries = doria_unicode::grapheme_boundaries(actual).skip(actual_skip);
    let mut expected_boundaries = doria_unicode::grapheme_boundaries(expected).skip(expected_skip);
    let mut actual_start = actual_boundaries.next().unwrap_or(actual.len());
    let mut expected_start = expected_boundaries.next().unwrap_or(expected.len());
    for index in 0..common {
        let actual_end = actual_boundaries.next().unwrap_or(actual.len());
        let expected_end = expected_boundaries.next().unwrap_or(expected.len());
        if actual[actual_start..actual_end] != expected[expected_start..expected_end] {
            return index;
        }
        actual_start = actual_end;
        expected_start = expected_end;
    }
    common
}

/// Produces one bounded, grapheme-aware difference on an assertion failure.
/// `mode` is 0 for equality, 1 for prefix, and 2 for suffix comparison.
///
/// # Safety
/// Both strings must be live Doria strings and `frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_string_assertion_difference(
    frame: *const DrStackFrameV3,
    actual: *const DrStringV1,
    expected: *const DrStringV1,
    mode: i64,
) -> *mut DrStringV1 {
    let actual = text(actual);
    let expected = text(expected);
    let relation = match mode {
        1 => "Prefix",
        2 => "Suffix",
        _ => "Value",
    };
    let index = first_differing_grapheme(actual, expected, mode == 2);
    let mut buffer = AssertionBuffer::new();
    let _ = write!(
        buffer,
        "First Differing Grapheme: {index}\nExpected {relation}: "
    );
    write_assertion_quoted(&mut buffer, expected);
    let _ = write!(buffer, "\nActual {relation}: ");
    write_assertion_quoted(&mut buffer, actual);
    let _ = write!(
        buffer,
        "\nExpected Grapheme Length: {}\nActual Grapheme Length: {}",
        doria_unicode::grapheme_count(expected),
        doria_unicode::grapheme_count(actual),
    );
    buffer.finish(frame)
}

/// Produces one bounded, byte-aware difference on a failed Bytes equality.
///
/// # Safety
/// Both values must be live Doria Bytes values and `frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_bytes_assertion_difference(
    frame: *const DrStackFrameV3,
    actual: *const DrBytesV1,
    expected: *const DrBytesV1,
) -> *mut DrStringV1 {
    let actual = bytes::contents(actual);
    let expected = bytes::contents(expected);
    let common = actual.len().min(expected.len());
    let mut buffer = AssertionBuffer::new();
    if let Some(index) = (0..common).find(|index| actual[*index] != expected[*index]) {
        let _ = write!(
            buffer,
            "First Differing Byte: {index}\nExpected Byte: {:02x}\nActual Byte: {:02x}",
            expected[index], actual[index],
        );
    } else {
        let _ = write!(
            buffer,
            "Expected Byte Length: {}\nActual Byte Length: {}\nDelta: {}",
            expected.len(),
            actual.len(),
            (actual.len() as i128) - (expected.len() as i128),
        );
    }
    buffer.finish(frame)
}

/// Produces one exact count delta without overflowing Doria's `int` domain.
///
/// # Safety
/// `frame` must be null or point to a live stack frame.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_assertion_count_difference(
    frame: *const DrStackFrameV3,
    actual: i64,
    expected: i64,
) -> *mut DrStringV1 {
    let mut buffer = AssertionBuffer::new();
    let _ = write!(
        buffer,
        "Expected Count: {expected}\nActual Count: {actual}\nDelta: {}",
        i128::from(actual) - i128::from(expected),
    );
    buffer.finish(frame)
}

/// Produces one bounded checked-Error presentation with escaped controls.
///
/// # Safety
/// Both values must be live Doria strings and `frame` must be null or valid.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_error_assertion_presentation(
    frame: *const DrStackFrameV3,
    error_type: *const DrStringV1,
    message: *const DrStringV1,
) -> *mut DrStringV1 {
    let mut buffer = AssertionBuffer::new();
    let _ = write!(buffer, "{}: ", text(error_type));
    write_assertion_escaped(&mut buffer, text(message));
    buffer.finish(frame)
}

fn write_assertion_enum(buffer: &mut AssertionBuffer, value: u64, type_name: &str, cases: &str) {
    let type_name = type_name.strip_prefix('?').unwrap_or(type_name);
    let case = cases.lines().find_map(|entry| {
        let (tag, name) = entry.split_once('\t')?;
        (tag.parse::<u64>().ok() == Some(value)).then_some(name)
    });
    if let Some(case) = case {
        let _ = write!(buffer, "{type_name}::{case}");
    } else {
        let _ = write!(buffer, "<{type_name}>");
    }
}

unsafe fn write_assertion_collection_value(
    buffer: &mut AssertionBuffer,
    present: bool,
    value: u64,
    kind: i64,
    type_name: &str,
    enum_cases: &str,
) {
    if !present {
        let _ = buffer.write_str("null");
        return;
    }
    match kind {
        1 => {
            let _ = buffer.write_str(if value == 0 { "false" } else { "true" });
        }
        2 => {
            let _ = write!(buffer, "{}", value as u8 as i8);
        }
        3 => {
            let _ = write!(buffer, "{}", value as u16 as i16);
        }
        4 => {
            let _ = write!(buffer, "{}", value as u32 as i32);
        }
        5 => {
            let _ = write!(buffer, "{}", value as i64);
        }
        6 => {
            let _ = write!(buffer, "{}", value as u8);
        }
        7 => {
            let _ = write!(buffer, "{}", value as u16);
        }
        8 => {
            let _ = write!(buffer, "{}", value as u32);
        }
        9 => {
            let _ = write!(buffer, "{value}");
        }
        10 => {
            let _ = write!(buffer, "{}", f32::from_bits(value as u32));
        }
        11 => {
            let _ = write!(buffer, "{}", f64::from_bits(value));
        }
        12 => write_assertion_quoted(buffer, text(value as *const DrStringV1)),
        13 => write_assertion_enum(buffer, value, type_name, enum_cases),
        _ => {
            let _ = write!(buffer, "<{type_name}>");
        }
    }
}

/// Produces one bounded public collection presentation without copying or
/// mutating the collection. The numeric kind vocabulary is compiler-private.
///
/// # Safety
/// The collection and string arguments must be live values of the shapes
/// described by the compiler-provided kind metadata.
#[no_mangle]
pub unsafe extern "C" fn dr_v4_collection_assertion_presentation(
    frame: *const DrStackFrameV3,
    value: *const u8,
    type_name: *const DrStringV1,
    collection_kind: i64,
    value_kind: i64,
    value_type_name: *const DrStringV1,
    value_enum_cases: *const DrStringV1,
    key_kind: i64,
    key_type_name: *const DrStringV1,
    key_enum_cases: *const DrStringV1,
) -> *mut DrStringV1 {
    const ITEM_LIMIT: usize = 8;
    let type_name = text(type_name);
    let value_type_name = text(value_type_name);
    let value_enum_cases = text(value_enum_cases);
    let key_type_name = text(key_type_name);
    let key_enum_cases = text(key_enum_cases);
    let mut buffer = AssertionBuffer::new();

    if collection_kind == 0 {
        let bytes = value.cast::<DrBytesV1>();
        let length = bytes::length(bytes);
        let _ = write!(buffer, "Bytes(length: {length}, hex: \"");
        let contents = bytes::contents(bytes);
        for (index, byte) in contents.iter().take(ITEM_LIMIT).enumerate() {
            if index != 0 {
                let _ = buffer.write_char(' ');
            }
            let _ = write!(buffer, "{byte:02x}");
        }
        if length > ITEM_LIMIT {
            let _ = buffer.write_str(" ...<truncated>");
        }
        let _ = buffer.write_str("\")");
        return buffer.finish(frame);
    }

    let collection = value.cast::<DrCollectionV1>();
    let length = collection::length(collection);
    match collection_kind {
        1 => {
            let _ = buffer.write_char('[');
        }
        3..=6 => {
            let _ = write!(buffer, "{type_name}(count: {length}) {{");
        }
        7 => {
            let _ = write!(buffer, "{type_name}(count: {length})");
            return buffer.finish(frame);
        }
        _ => {
            let _ = write!(buffer, "{type_name}(count: {length}) [");
        }
    }

    for index in 0..length.min(ITEM_LIMIT) {
        if index != 0 {
            let _ = buffer.write_str(", ");
        }
        if matches!(collection_kind, 3 | 4) {
            write_assertion_collection_value(
                &mut buffer,
                true,
                collection::assertion_key_at(collection, index),
                key_kind,
                key_type_name,
                key_enum_cases,
            );
            let _ = buffer.write_str(" => ");
        }
        let (present, value) = collection::assertion_value_at(collection, index);
        write_assertion_collection_value(
            &mut buffer,
            present,
            value,
            value_kind,
            value_type_name,
            value_enum_cases,
        );
    }
    if length > ITEM_LIMIT {
        if ITEM_LIMIT != 0 {
            let _ = buffer.write_str(", ");
        }
        let _ = buffer.write_str("...<truncated>");
    }
    let _ = buffer.write_char(if matches!(collection_kind, 3..=6) {
        '}'
    } else {
        ']'
    });
    buffer.finish(frame)
}

unsafe fn transform(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    mapping: CaseMapping,
) -> *mut DrStringV1 {
    let source = text(value);
    let length = doria_unicode::case_output_length(source, mapping)
        .unwrap_or_else(|error| panic_error(frame, error));
    let result = new_result(frame, length);
    let output = core::slice::from_raw_parts_mut(string_bytes_mut(result), length);
    if doria_unicode::write_case(source, mapping, output).is_err() {
        panic_error(frame, StringError::ResultTooLarge);
    }
    result
}

unsafe fn transform_first(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    mapping: CaseMapping,
) -> *mut DrStringV1 {
    let source = text(value);
    let length = doria_unicode::first_case_output_length(source, mapping)
        .unwrap_or_else(|error| panic_error(frame, error));
    let result = new_result(frame, length);
    let output = core::slice::from_raw_parts_mut(string_bytes_mut(result), length);
    if doria_unicode::write_first_case(source, mapping, output).is_err() {
        panic_error(frame, StringError::ResultTooLarge);
    }
    result
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_grapheme_length(value: *const DrStringV1) -> usize {
    doria_unicode::grapheme_count(text(value))
}

/// The end of the grapheme cluster that starts at byte `offset`
/// (Decision 0147). Compiler-private: only the `$text->graphemes` cursor
/// calls it.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_grapheme_boundary_after(
    value: *const DrStringV1,
    offset: i64,
) -> i64 {
    let source = text(value);
    let offset = usize::try_from(offset).unwrap_or(source.len());
    // A Doria string never exceeds `i64::MAX` bytes.
    doria_unicode::grapheme_boundary_after(source, offset) as i64
}

/// The text between two cluster boundaries as a new string (Decision
/// 0147). Compiler-private, like the boundary walk.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_text_between(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    start: i64,
    end: i64,
) -> *mut DrStringV1 {
    let source = text(value);
    let range = match (usize::try_from(start), usize::try_from(end)) {
        (Ok(start), Ok(end)) if !doria_unicode::text_between(source, start, end).is_empty() => {
            start..end
        }
        _ => 0..0,
    };
    copy_range(frame, source, range)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_display_width(value: *const DrStringV1) -> usize {
    doria_unicode::display_width(text(value))
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_is_empty(value: *const DrStringV1) -> u8 {
    u8::from(crate::dr_v1_string_byte_length(value) == 0)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_to_bytes(value: *const DrStringV1) -> *mut DrBytesV1 {
    bytes::copy(
        crate::dr_v1_string_data(value),
        crate::dr_v1_string_byte_length(value),
    )
}

unsafe fn trim(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    mode: TrimMode,
) -> *mut DrStringV1 {
    let source = text(value);
    let range = doria_unicode::trim_range(source, mode);
    if range.start == 0 && range.end == source.len() {
        return dr_v1_string_retain(value.cast_mut());
    }
    copy_range(frame, source, range)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_trim(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    trim(frame, value, TrimMode::Both)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_trim_start(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    trim(frame, value, TrimMode::Start)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_trim_end(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    trim(frame, value, TrimMode::End)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_lower(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    transform(frame, value, CaseMapping::Lower)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_upper(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    transform(frame, value, CaseMapping::Upper)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_lower_first(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    transform_first(frame, value, CaseMapping::Lower)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_upper_first(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
) -> *mut DrStringV1 {
    transform_first(frame, value, CaseMapping::Upper)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_contains(
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
) -> u8 {
    u8::from(doria_unicode::contains(text(text_value), text(needle)))
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_starts_with(
    text_value: *const DrStringV1,
    prefix: *const DrStringV1,
) -> u8 {
    u8::from(doria_unicode::starts_with(text(text_value), text(prefix)))
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_ends_with(
    text_value: *const DrStringV1,
    suffix: *const DrStringV1,
) -> u8 {
    u8::from(doria_unicode::ends_with(text(text_value), text(suffix)))
}

unsafe fn ignore_case_predicate(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
    predicate: impl FnOnce(&str, &str) -> Result<bool, StringError>,
) -> u8 {
    u8::from(
        predicate(text(text_value), text(needle)).unwrap_or_else(|error| panic_error(frame, error)),
    )
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_contains_ignore_case(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
) -> u8 {
    ignore_case_predicate(
        frame,
        text_value,
        needle,
        doria_unicode::contains_ignore_case,
    )
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_starts_with_ignore_case(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    prefix: *const DrStringV1,
) -> u8 {
    ignore_case_predicate(
        frame,
        text_value,
        prefix,
        doria_unicode::starts_with_ignore_case,
    )
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_ends_with_ignore_case(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    suffix: *const DrStringV1,
) -> u8 {
    ignore_case_predicate(
        frame,
        text_value,
        suffix,
        doria_unicode::ends_with_ignore_case,
    )
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_equals_ignore_case(
    frame: *const DrStackFrameV3,
    left: *const DrStringV1,
    right: *const DrStringV1,
) -> u8 {
    let left = text(left);
    let right = text(right);
    let scratch_length = doria_unicode::case_output_length(left, CaseMapping::Fold)
        .unwrap_or_else(|error| panic_error(frame, error));
    let scratch = if scratch_length == 0 {
        ptr::null_mut()
    } else {
        let scratch = allocate(scratch_length);
        if scratch.is_null() {
            panic_error(frame, StringError::ResultTooLarge);
        }
        scratch
    };
    let mut empty_scratch = [];
    let scratch_slice = if scratch_length == 0 {
        empty_scratch.as_mut_slice()
    } else {
        core::slice::from_raw_parts_mut(scratch, scratch_length)
    };
    let equal = doria_unicode::equals_ignore_case(left, right, scratch_slice)
        .unwrap_or_else(|error| panic_error(frame, error));
    if !scratch.is_null() {
        deallocate(scratch);
    }
    u8::from(equal)
}

unsafe fn index_of(
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
    found: *mut u8,
    last: bool,
) -> i64 {
    let result = if last {
        doria_unicode::last_index_of(text(text_value), text(needle))
    } else {
        doria_unicode::first_index_of(text(text_value), text(needle))
    };
    if let Some(index) = result.and_then(|index| i64::try_from(index).ok()) {
        *found = 1;
        index
    } else {
        *found = 0;
        0
    }
}

unsafe fn index_of_ignore_case(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
    found: *mut u8,
    last: bool,
) -> i64 {
    let result = if last {
        doria_unicode::last_index_of_ignore_case(text(text_value), text(needle))
    } else {
        doria_unicode::first_index_of_ignore_case(text(text_value), text(needle))
    }
    .unwrap_or_else(|error| panic_error(frame, error));
    if let Some(index) = result.and_then(|index| i64::try_from(index).ok()) {
        *found = 1;
        index
    } else {
        *found = 0;
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_index_of(
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
    found: *mut u8,
) -> i64 {
    index_of(text_value, needle, found, false)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_last_index_of(
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
    found: *mut u8,
) -> i64 {
    index_of(text_value, needle, found, true)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_index_of_ignore_case(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
    found: *mut u8,
) -> i64 {
    index_of_ignore_case(frame, text_value, needle, found, false)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_last_index_of_ignore_case(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
    found: *mut u8,
) -> i64 {
    index_of_ignore_case(frame, text_value, needle, found, true)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_count_occurrences(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    needle: *const DrStringV1,
) -> i64 {
    let count = doria_unicode::count_occurrences(text(text_value), text(needle))
        .unwrap_or_else(|error| panic_error(frame, error));
    i64::try_from(count).unwrap_or_else(|_| panic_error(frame, StringError::ResultTooLarge))
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_replace(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    search: *const DrStringV1,
    replacement: *const DrStringV1,
) -> *mut DrStringV1 {
    let source = text(text_value);
    let search = text(search);
    let replacement = text(replacement);
    let length = doria_unicode::replacement_output_length(source, search, replacement)
        .unwrap_or_else(|error| panic_error(frame, error));
    let result = new_result(frame, length);
    let output = core::slice::from_raw_parts_mut(string_bytes_mut(result), length);
    doria_unicode::write_replacement(source, search, replacement, output)
        .unwrap_or_else(|error| panic_error(frame, error));
    result
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_split(
    frame: *const DrStackFrameV3,
    text_value: *const DrStringV1,
    separator: *const DrStringV1,
) -> *mut DrCollectionV1 {
    let source = text(text_value);
    let separator = text(separator);
    let count = doria_unicode::split_field_count(source, separator)
        .unwrap_or_else(|error| panic_error(frame, error));
    let result = collection::new(count, false, false, mem::size_of::<*mut DrStringV1>() as u8);
    doria_unicode::split_fields(source, separator, |field| {
        let value = crate::dr_v1_string_from_utf8(field.as_ptr(), field.len());
        collection::push(result, value as u64);
    });
    result
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_join(
    frame: *const DrStackFrameV3,
    separator: *const DrStringV1,
    values: *const DrCollectionV1,
) -> *mut DrStringV1 {
    let separator_length = crate::dr_v1_string_byte_length(separator);
    let count = collection::length(values);
    let mut length = doria_unicode::checked_mul(separator_length, count.saturating_sub(1))
        .unwrap_or_else(|error| panic_error(frame, error));
    for index in 0..count {
        let value = collection::value_at(frame, values, index) as usize as *const DrStringV1;
        length = doria_unicode::checked_add(length, crate::dr_v1_string_byte_length(value))
            .unwrap_or_else(|error| panic_error(frame, error));
    }
    let result = new_result(frame, length);
    let mut cursor = 0usize;
    for index in 0..count {
        if index != 0 {
            ptr::copy_nonoverlapping(
                crate::dr_v1_string_data(separator),
                string_bytes_mut(result).add(cursor),
                separator_length,
            );
            cursor += separator_length;
        }
        let value = collection::value_at(frame, values, index) as usize as *const DrStringV1;
        let value_length = crate::dr_v1_string_byte_length(value);
        ptr::copy_nonoverlapping(
            crate::dr_v1_string_data(value),
            string_bytes_mut(result).add(cursor),
            value_length,
        );
        cursor += value_length;
    }
    result
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_slice(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    start: i64,
    length: i64,
    has_length: u8,
) -> *mut DrStringV1 {
    let source = text(value);
    let range = doria_unicode::slice_range(source, start, (has_length != 0).then_some(length))
        .unwrap_or_else(|error| match error {
            StringError::SliceLengthNegative => dr_v2_panic_signed_fact(
                frame,
                b"P1201".as_ptr(),
                5,
                doria_diagnostic_catalogue::STRING_SLICE_LENGTH_FACT.as_ptr(),
                doria_diagnostic_catalogue::STRING_SLICE_LENGTH_FACT.len(),
                length,
            ),
            error => panic_error(frame, error),
        });
    copy_range(frame, source, range)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_repeat(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    count: i64,
) -> *mut DrStringV1 {
    let source = text(value);
    let length =
        doria_unicode::repetition_output_length(source, count).unwrap_or_else(
            |error| match error {
                StringError::RepetitionCountNegative => dr_v2_panic_signed_fact(
                    frame,
                    b"P1204".as_ptr(),
                    5,
                    doria_diagnostic_catalogue::STRING_REPETITION_COUNT_FACT.as_ptr(),
                    doria_diagnostic_catalogue::STRING_REPETITION_COUNT_FACT.len(),
                    count,
                ),
                error => panic_error(frame, error),
            },
        );
    let result = new_result(frame, length);
    let output = core::slice::from_raw_parts_mut(string_bytes_mut(result), length);
    doria_unicode::write_repetition(source, count, output)
        .unwrap_or_else(|error| panic_error(frame, error));
    result
}

unsafe fn pad(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    target_length: i64,
    padding: *const DrStringV1,
    side: PadSide,
) -> *mut DrStringV1 {
    let source = text(value);
    let padding = text(padding);
    let panic = |error| match error {
        StringError::PaddingTextEmpty => dr_v2_panic_string_padding_empty(
            frame,
            u8::from(side == PadSide::Start),
            value,
            doria_unicode::grapheme_count(source),
            target_length,
            doria_unicode::grapheme_count(padding),
        ),
        StringError::PaddingLengthNegative => dr_v2_panic_signed_fact(
            frame,
            b"P1202".as_ptr(),
            5,
            doria_diagnostic_catalogue::STRING_PADDING_REQUESTED_LENGTH_FACT.as_ptr(),
            doria_diagnostic_catalogue::STRING_PADDING_REQUESTED_LENGTH_FACT.len(),
            target_length,
        ),
        error => panic_error(frame, error),
    };
    let length =
        doria_unicode::padding_output_length(source, target_length, padding).unwrap_or_else(panic);
    let result = new_result(frame, length);
    let output = core::slice::from_raw_parts_mut(string_bytes_mut(result), length);
    doria_unicode::write_padding(source, target_length, padding, side, output)
        .unwrap_or_else(panic);
    result
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_pad_start(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    target_length: i64,
    padding: *const DrStringV1,
) -> *mut DrStringV1 {
    pad(frame, value, target_length, padding, PadSide::Start)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_pad_end(
    frame: *const DrStackFrameV3,
    value: *const DrStringV1,
    target_length: i64,
    padding: *const DrStringV1,
) -> *mut DrStringV1 {
    pad(frame, value, target_length, padding, PadSide::End)
}

#[no_mangle]
pub unsafe extern "C" fn dr_v1_string_from_bytes(value: *const DrBytesV1) -> *mut DrStringV1 {
    text_from(bytes::contents(value))
}

/// Text from `length` bytes of a buffer, or null when they are not UTF-8.
/// Panics with P1304 when the buffer has no such bytes.
///
/// # Safety
/// `value` must be a live byte buffer, and `frame` null or a valid frame chain.
#[no_mangle]
pub unsafe extern "C" fn dr_v2_string_from_bytes_at(
    frame: *const DrStackFrameV3,
    value: *const DrBytesV1,
    start: i64,
    length: i64,
) -> *mut DrStringV1 {
    let data = crate::byte_region::dr_v2_bytes_region(frame, value, start, length);
    if length == 0 {
        // An empty buffer may have no storage to point into.
        return text_from(&[]);
    }
    text_from(core::slice::from_raw_parts(data, length as usize))
}

unsafe fn text_from(source: &[u8]) -> *mut DrStringV1 {
    if core::str::from_utf8(source).is_err() {
        return ptr::null_mut();
    }
    crate::dr_v1_string_from_utf8(source.as_ptr(), source.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::fmt::Write;

    unsafe fn string(value: &str) -> *mut DrStringV1 {
        crate::dr_v1_string_from_utf8(value.as_ptr(), value.len())
    }

    unsafe fn read(value: *const DrStringV1) -> &'static str {
        text(value)
    }

    #[test]
    fn assertion_buffer_appends_truncation_marker_after_a_utf8_boundary() {
        unsafe {
            let mut buffer = AssertionBuffer::new();
            let prefix =
                "a".repeat(ASSERTION_PRESENTATION_LIMIT - ASSERTION_TRUNCATION_MARKER.len() - 1);
            buffer.write_str(&prefix).expect("write prefix");
            buffer.write_str("é").expect("truncate at UTF-8 boundary");

            let result = buffer.finish(ptr::null());
            let presentation = read(result);
            assert_eq!(
                presentation,
                format!(
                    "{prefix}{}",
                    core::str::from_utf8(ASSERTION_TRUNCATION_MARKER).unwrap()
                )
            );
            assert!(!presentation.as_bytes().contains(&0));
            crate::dr_v1_string_release(result);
        }
    }

    #[test]
    fn present_nullable_enum_values_use_the_public_case_name() {
        unsafe {
            let mut buffer = AssertionBuffer::new();
            write_assertion_enum(&mut buffer, 1, "?State", "0\tWaiting\n1\tReady");
            let result = buffer.finish(ptr::null());
            assert_eq!(read(result), "State::Ready");
            crate::dr_v1_string_release(result);
        }
    }

    #[test]
    fn runtime_string_operations_preserve_unicode_and_ownership() {
        unsafe {
            let family = string("👨‍👩‍👧‍👦");
            assert_eq!(dr_v1_string_grapheme_length(family), 1);
            assert_eq!(dr_v1_string_display_width(family), 2);
            let mixed = string("e\u{301}👍🏾\r\n");
            let mut clusters = Vec::new();
            let mut start = 0;
            while start < 13 {
                let end = dr_v1_string_grapheme_boundary_after(mixed, start);
                let cluster = dr_v2_string_text_between(ptr::null(), mixed, start, end);
                clusters.push(read(cluster).to_string());
                crate::dr_v1_string_release(cluster);
                start = end;
            }
            assert_eq!(clusters, ["e\u{301}", "👍🏾", "\r\n"]);
            assert_eq!(dr_v1_string_grapheme_boundary_after(mixed, 13), 13);
            let broken = dr_v2_string_text_between(ptr::null(), mixed, 1, 2);
            assert_eq!(read(broken), "");
            crate::dr_v1_string_release(broken);
            crate::dr_v1_string_release(mixed);
            assert_eq!(crate::dr_v1_string_byte_length(family), 25);
            assert_eq!(dr_v1_string_is_empty(family), 0);

            let source = string("\u{2003}Straße 👍🏾\u{00a0}");
            let trimmed = dr_v2_string_trim(ptr::null(), source);
            let upper = dr_v2_string_upper(ptr::null(), trimmed);
            assert_eq!(read(trimmed), "Straße 👍🏾");
            assert_eq!(read(upper), "STRASSE 👍🏾");

            let folded = string("STRASSE 👍🏾");
            assert_eq!(
                dr_v2_string_equals_ignore_case(ptr::null(), trimmed, folded),
                1
            );
            let empty_left = string("");
            let empty_right = string("");
            assert_eq!(
                dr_v2_string_equals_ignore_case(ptr::null(), empty_left, empty_right),
                1
            );
            let first = string("ßTRASSE");
            let upper_first = dr_v2_string_upper_first(ptr::null(), first);
            assert_eq!(read(upper_first), "SSTRASSE");

            let case_needle = string("strasse");
            let mut found = 0;
            assert_eq!(
                dr_v2_string_index_of_ignore_case(ptr::null(), trimmed, case_needle, &mut found,),
                0
            );
            assert_eq!(found, 1);
            let repeated = string("aaaa");
            let occurrence = string("aa");
            assert_eq!(
                dr_v2_string_count_occurrences(ptr::null(), repeated, occurrence),
                2
            );

            crate::dr_v1_string_release(family);
            crate::dr_v1_string_release(source);
            crate::dr_v1_string_release(trimmed);
            crate::dr_v1_string_release(upper);
            crate::dr_v1_string_release(folded);
            crate::dr_v1_string_release(empty_left);
            crate::dr_v1_string_release(empty_right);
            crate::dr_v1_string_release(first);
            crate::dr_v1_string_release(upper_first);
            crate::dr_v1_string_release(case_needle);
            crate::dr_v1_string_release(repeated);
            crate::dr_v1_string_release(occurrence);
        }
    }

    #[test]
    fn split_join_and_bytes_conversion_create_independent_owned_values() {
        unsafe {
            let source = string("one,👍🏾,three");
            let separator = string(",");
            let fields = dr_v2_string_split(ptr::null(), source, separator);
            assert_eq!(collection::length(fields), 3);
            let joined = dr_v2_string_join(ptr::null(), separator, fields);
            assert_eq!(read(joined), "one,👍🏾,three");

            let bytes = dr_v1_string_to_bytes(source);
            bytes::set(ptr::null(), bytes, 0, b'O');
            assert_eq!(read(source), "one,👍🏾,three");
            let round_trip = dr_v1_string_from_bytes(bytes);
            assert_eq!(read(round_trip), "One,👍🏾,three");

            for index in 0..collection::length(fields) {
                crate::dr_v1_string_release(
                    collection::value_at(ptr::null(), fields, index) as usize as *mut DrStringV1
                );
            }
            collection::free(fields);
            bytes::free(bytes);
            crate::dr_v1_string_release(round_trip);
            crate::dr_v1_string_release(joined);
            crate::dr_v1_string_release(separator);
            crate::dr_v1_string_release(source);
        }
    }

    #[test]
    fn legacy_length_symbol_forwards_to_explicit_byte_length() {
        unsafe {
            let value = string("👍🏾");
            assert_eq!(crate::dr_v1_string_length(value), 8);
            assert_eq!(crate::dr_v1_string_byte_length(value), 8);
            assert_eq!(dr_v1_string_grapheme_length(value), 1);
            crate::dr_v1_string_release(value);
        }
    }

    #[test]
    fn invalid_utf8_bytes_produce_an_absent_string_without_aliasing() {
        unsafe {
            let invalid = [0xff, 0xfe];
            let bytes = bytes::copy(invalid.as_ptr(), invalid.len());
            assert!(dr_v1_string_from_bytes(bytes).is_null());
            bytes::set(ptr::null(), bytes, 0, b'D');
            assert!(dr_v1_string_from_bytes(bytes).is_null());
            bytes::free(bytes);
        }
    }

    #[test]
    fn part_of_a_buffer_converts_to_text_when_it_is_valid() {
        unsafe {
            let source = "aé\u{1f600}".as_bytes();
            let bytes = bytes::copy(source.as_ptr(), source.len());
            for (start, length, expected) in [
                (0, 1, Some("a")),
                (1, 2, Some("é")),
                (3, 4, Some("\u{1f600}")),
                (7, 0, Some("")),
                (1, 1, None),
                (4, 3, None),
            ] {
                let text = dr_v2_string_from_bytes_at(ptr::null(), bytes, start, length);
                assert_eq!((!text.is_null()).then(|| read(text)), expected);
                if !text.is_null() {
                    crate::dr_v1_string_release(text);
                }
            }
            bytes::free(bytes);
            let empty = bytes::copy(ptr::null(), 0);
            let text = dr_v2_string_from_bytes_at(ptr::null(), empty, 0, 0);
            assert_eq!(read(text), "");
            crate::dr_v1_string_release(text);
            bytes::free(empty);
        }
    }

    #[test]
    fn empty_bytes_without_an_allocation_convert_to_the_empty_string() {
        unsafe {
            let bytes = bytes::copy(ptr::null(), 0);
            assert!(bytes::data(bytes).is_null() || bytes::length(bytes) == 0);
            let text = dr_v1_string_from_bytes(bytes);
            assert!(!text.is_null());
            assert_eq!((*text).byte_length, 0);
            bytes::free(bytes);
        }
    }
}
