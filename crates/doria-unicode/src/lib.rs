#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::iter;
use core::ops::Range;

use icu_casemap::CaseMapper;
use icu_locale_core::LanguageIdentifier;
use icu_properties::{
    props::{
        DefaultIgnorableCodePoint, EastAsianWidth, Emoji, EmojiPresentation, GeneralCategory,
        WhiteSpace,
    },
    CodePointMapData, CodePointSetData,
};
use icu_segmenter::GraphemeClusterSegmenter;
use writeable::Writeable;

mod search;
pub mod tables;

use search::{aligned_matches, has_aligned_match, is_grapheme_boundary};

pub const UNICODE_VERSION: &str = "17.0.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringError {
    ResultTooLarge,
    SliceLengthNegative,
    RepetitionCountNegative,
    PaddingLengthNegative,
    PaddingTextEmpty,
}

impl StringError {
    pub const fn panic_message(self) -> &'static str {
        match self {
            Self::ResultTooLarge => "String Result Is Too Large",
            Self::SliceLengthNegative => "String Slice Length Cannot Be Negative",
            Self::RepetitionCountNegative => "String Repetition Count Cannot Be Negative",
            Self::PaddingLengthNegative => "String Padding Length Cannot Be Negative",
            Self::PaddingTextEmpty => "String Padding Text Cannot Be Empty",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimMode {
    Both,
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseMapping {
    Lower,
    Upper,
    Fold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadSide {
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Match {
    grapheme_index: usize,
    byte_range: Range<usize>,
}

pub const fn checked_add(left: usize, right: usize) -> Result<usize, StringError> {
    match left.checked_add(right) {
        Some(value) => Ok(value),
        None => Err(StringError::ResultTooLarge),
    }
}

pub const fn checked_mul(left: usize, right: usize) -> Result<usize, StringError> {
    match left.checked_mul(right) {
        Some(value) => Ok(value),
        None => Err(StringError::ResultTooLarge),
    }
}

pub fn grapheme_boundaries(text: &str) -> impl Iterator<Item = usize> + '_ {
    GraphemeClusterSegmenter::new().segment_str(text)
}

pub fn grapheme_count(text: &str) -> usize {
    if text.is_ascii() {
        // CR LF is the only cluster of two ASCII characters.
        let bytes = text.as_bytes();
        let joined = iter::zip(bytes, bytes.iter().skip(1));
        return bytes.len() - joined.filter(|pair| *pair == (&b'\r', &b'\n')).count();
    }
    grapheme_boundaries(text).count().saturating_sub(1)
}

/// The end of the grapheme cluster that starts at byte `offset`, which is
/// a cluster boundary; `text.len()` from the end. A walk from 0 that keeps
/// calling this visits the same clusters `grapheme_count` counts.
pub fn grapheme_boundary_after(text: &str, offset: usize) -> usize {
    if offset >= text.len() || !text.is_char_boundary(offset) {
        return text.len();
    }
    let bytes = text.as_bytes();
    // An ASCII character other than CR is a whole cluster unless a
    // non-ASCII character follows it; extending characters are not ASCII.
    if bytes[offset].is_ascii()
        && bytes[offset] != b'\r'
        && bytes.get(offset + 1).is_none_or(u8::is_ascii)
    {
        return offset + 1;
    }
    grapheme_boundaries(&text[offset..])
        .nth(1)
        .map_or(text.len(), |end| offset + end)
}

/// The text between two byte offsets, or an empty string when the range is
/// not a range of characters in `text`.
pub fn text_between(text: &str, start: usize, end: usize) -> &str {
    text.get(start..end).unwrap_or("")
}

pub const fn byte_length(text: &str) -> usize {
    text.len()
}

/// The number of terminal cells `text` occupies: the sum of its grapheme
/// clusters' widths. See [`grapheme_display_width`] for one cluster.
pub fn display_width(text: &str) -> usize {
    if text.is_ascii() {
        // Every ASCII character is its own cell except the control characters.
        return text
            .bytes()
            .filter(|byte| matches!(byte, 0x20..=0x7e))
            .count();
    }
    let mut width = 0;
    let mut start = 0;
    for end in grapheme_boundaries(text).skip(1) {
        width += grapheme_display_width(&text[start..end]);
        start = end;
    }
    width
}

/// The cells one grapheme cluster occupies. The first character that is drawn
/// decides: an East Asian Wide or Fullwidth character takes two cells, as does
/// an emoji shown as an emoji (by default, or chosen with U+FE0F). Every other
/// drawn character takes one cell, East Asian Ambiguous characters included.
/// A cluster with nothing drawn takes none: control characters, line and
/// paragraph separators, format characters, combining marks and default
/// ignorable characters are not drawn.
pub fn grapheme_display_width(cluster: &str) -> usize {
    let Some(base) = cluster.chars().find(|character| is_drawn(*character)) else {
        return 0;
    };
    let wide = matches!(
        CodePointMapData::<EastAsianWidth>::new().get(base),
        EastAsianWidth::Wide | EastAsianWidth::Fullwidth
    );
    let emoji = CodePointSetData::new::<EmojiPresentation>().contains(base)
        || (CodePointSetData::new::<Emoji>().contains(base) && cluster.contains('\u{fe0f}'));
    if wide || emoji {
        2
    } else {
        1
    }
}

fn is_drawn(character: char) -> bool {
    !matches!(
        CodePointMapData::<GeneralCategory>::new().get(character),
        GeneralCategory::Control
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::Format
            | GeneralCategory::NonspacingMark
            | GeneralCategory::EnclosingMark
    ) && !CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(character)
}

pub const fn is_empty(text: &str) -> bool {
    text.is_empty()
}

pub fn trim_range(text: &str, mode: TrimMode) -> Range<usize> {
    let white_space = CodePointSetData::new::<WhiteSpace>();
    let start = if matches!(mode, TrimMode::Both | TrimMode::Start) {
        text.char_indices()
            .find_map(|(index, ch)| (!white_space.contains(ch)).then_some(index))
            .unwrap_or(text.len())
    } else {
        0
    };
    let end = if matches!(mode, TrimMode::Both | TrimMode::End) {
        text.char_indices()
            .rev()
            .find_map(|(index, ch)| (!white_space.contains(ch)).then_some(index + ch.len_utf8()))
            .unwrap_or(0)
    } else {
        text.len()
    };
    start.min(end)..end
}

/// The non-overlapping matches from left to right, by their byte range.
fn separate_matches<'a>(text: &'a str, needle: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut matches = aligned_matches(text, needle);
    iter::from_fn(move || {
        let start = matches.next()?;
        let end = start + needle.len();
        matches.skip_to(end);
        Some(start..end)
    })
}

/// The position of a match counted in clusters. A match begins at a boundary,
/// so the text before it holds the same clusters as in the whole text.
fn grapheme_index(text: &str, start: Option<usize>) -> Option<usize> {
    start.map(|start| grapheme_count(&text[..start]))
}

/// The place of the first `byte` in `bytes`.
pub fn find_byte(bytes: &[u8], byte: u8) -> Option<usize> {
    search::find_byte(bytes, byte)
}

pub fn first_index_of(text: &str, needle: &str) -> Option<usize> {
    grapheme_index(text, aligned_matches(text, needle).next())
}

pub fn last_index_of(text: &str, needle: &str) -> Option<usize> {
    grapheme_index(text, aligned_matches(text, needle).last())
}

pub fn contains(text: &str, needle: &str) -> bool {
    needle.is_empty() || has_aligned_match(text, needle)
}

pub fn starts_with(text: &str, prefix: &str) -> bool {
    text.starts_with(prefix) && is_grapheme_boundary(text, prefix.len())
}

pub fn ends_with(text: &str, suffix: &str) -> bool {
    text.ends_with(suffix) && is_grapheme_boundary(text, text.len() - suffix.len())
}

pub fn count_occurrences(text: &str, needle: &str) -> Result<usize, StringError> {
    if needle.is_empty() {
        return checked_add(grapheme_count(text), 1);
    }
    Ok(separate_matches(text, needle).count())
}

fn ignore_case_matches(text: &str, needle: &str) -> Result<Vec<Match>, StringError> {
    let folded_text = FoldedText::new(text)?;
    let folded_needle = folded_string(needle)?;
    let mut matches = Vec::new();
    matches
        .try_reserve(folded_text.boundaries.len())
        .map_err(|_| StringError::ResultTooLarge)?;

    for (index, start) in folded_text.boundaries.iter().enumerate() {
        let end = checked_add(start.folded_offset, folded_needle.len())?;
        let Ok(end_index) = folded_text
            .boundaries
            .binary_search_by_key(&end, |boundary| boundary.folded_offset)
        else {
            continue;
        };
        if folded_text.text.as_bytes().get(start.folded_offset..end)
            == Some(folded_needle.as_bytes())
        {
            matches.push(Match {
                grapheme_index: index,
                byte_range: start.original_offset
                    ..folded_text.boundaries[end_index].original_offset,
            });
        }
    }
    Ok(matches)
}

/// The operands in lower case when both are ASCII. Each byte then folds to one
/// byte, so positions in the result are positions in the text.
fn lower_ascii(text: &str, needle: &str) -> Result<Option<(String, String)>, StringError> {
    if !text.is_ascii() || !needle.is_ascii() {
        return Ok(None);
    }
    let lower = |text: &str| {
        let mut lower = String::new();
        lower
            .try_reserve_exact(text.len())
            .map_err(|_| StringError::ResultTooLarge)?;
        lower.push_str(text);
        lower.make_ascii_lowercase();
        Ok(lower)
    };
    Ok(Some((lower(text)?, lower(needle)?)))
}

pub fn first_index_of_ignore_case(text: &str, needle: &str) -> Result<Option<usize>, StringError> {
    if let Some((text, needle)) = lower_ascii(text, needle)? {
        return Ok(first_index_of(&text, &needle));
    }
    Ok(ignore_case_matches(text, needle)?
        .first()
        .map(|found| found.grapheme_index))
}

pub fn last_index_of_ignore_case(text: &str, needle: &str) -> Result<Option<usize>, StringError> {
    if let Some((text, needle)) = lower_ascii(text, needle)? {
        return Ok(last_index_of(&text, &needle));
    }
    Ok(ignore_case_matches(text, needle)?
        .last()
        .map(|found| found.grapheme_index))
}

pub fn contains_ignore_case(text: &str, needle: &str) -> Result<bool, StringError> {
    if let Some((text, needle)) = lower_ascii(text, needle)? {
        return Ok(contains(&text, &needle));
    }
    Ok(!ignore_case_matches(text, needle)?.is_empty())
}

pub fn starts_with_ignore_case(text: &str, prefix: &str) -> Result<bool, StringError> {
    if text.is_ascii() && prefix.is_ascii() {
        let start = text.get(..prefix.len());
        return Ok(
            start.is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                && is_grapheme_boundary(text, prefix.len()),
        );
    }
    Ok(ignore_case_matches(text, prefix)?
        .first()
        .is_some_and(|found| found.byte_range.start == 0))
}

pub fn ends_with_ignore_case(text: &str, suffix: &str) -> Result<bool, StringError> {
    if text.is_ascii() && suffix.is_ascii() {
        let start = text.len().checked_sub(suffix.len());
        return Ok(start.is_some_and(|start| {
            text[start..].eq_ignore_ascii_case(suffix) && is_grapheme_boundary(text, start)
        }));
    }
    Ok(ignore_case_matches(text, suffix)?
        .iter()
        .any(|found| found.byte_range.end == text.len()))
}

pub fn split_fields<'a>(text: &'a str, separator: &'a str, mut field: impl FnMut(&'a str)) {
    if separator.is_empty() {
        let mut boundaries = grapheme_boundaries(text);
        let Some(mut start) = boundaries.next() else {
            return;
        };
        for end in boundaries {
            if start != end {
                field(&text[start..end]);
            }
            start = end;
        }
        return;
    }

    let mut cursor = 0usize;
    for found in separate_matches(text, separator) {
        field(&text[cursor..found.start]);
        cursor = found.end;
    }
    field(&text[cursor..]);
}

pub fn split_field_count(text: &str, separator: &str) -> Result<usize, StringError> {
    let mut count = 0usize;
    let mut overflow = false;
    split_fields(text, separator, |_| {
        if let Some(next) = count.checked_add(1) {
            count = next;
        } else {
            overflow = true;
        }
    });
    if overflow {
        Err(StringError::ResultTooLarge)
    } else {
        Ok(count)
    }
}

pub fn slice_range(
    text: &str,
    start: i64,
    length: Option<i64>,
) -> Result<Range<usize>, StringError> {
    if length.is_some_and(|length| length < 0) {
        return Err(StringError::SliceLengthNegative);
    }
    let mut boundaries = Vec::new();
    for boundary in grapheme_boundaries(text) {
        boundaries
            .try_reserve(1)
            .map_err(|_| StringError::ResultTooLarge)?;
        boundaries.push(boundary);
    }
    let count = boundaries.len().saturating_sub(1);
    let start_index = if start < 0 {
        let magnitude = start.unsigned_abs();
        count.saturating_sub(usize::try_from(magnitude).unwrap_or(usize::MAX))
    } else {
        usize::try_from(start).unwrap_or(usize::MAX).min(count)
    };
    let wanted = length
        .map(|length| usize::try_from(length).unwrap_or(usize::MAX))
        .unwrap_or_else(|| count.saturating_sub(start_index));
    let end_index = start_index.saturating_add(wanted).min(count);
    Ok(boundaries[start_index]..boundaries[end_index])
}

pub fn case_output_length(text: &str, mapping: CaseMapping) -> Result<usize, StringError> {
    let mut writer = CountingWriter::default();
    write_case_to(text, mapping, &mut writer).map_err(|_| StringError::ResultTooLarge)?;
    Ok(writer.length)
}

pub fn write_case(
    text: &str,
    mapping: CaseMapping,
    output: &mut [u8],
) -> Result<usize, StringError> {
    let mut writer = SliceWriter::new(output);
    write_case_to(text, mapping, &mut writer).map_err(|_| StringError::ResultTooLarge)?;
    Ok(writer.written)
}

pub fn first_case_output_length(text: &str, mapping: CaseMapping) -> Result<usize, StringError> {
    let first_end = grapheme_boundaries(text).nth(1).unwrap_or(0);
    checked_add(
        case_output_length(&text[..first_end], mapping)?,
        text.len().saturating_sub(first_end),
    )
}

pub fn write_first_case(
    text: &str,
    mapping: CaseMapping,
    output: &mut [u8],
) -> Result<usize, StringError> {
    let first_end = grapheme_boundaries(text).nth(1).unwrap_or(0);
    let mut writer = SliceWriter::new(output);
    write_case_to(&text[..first_end], mapping, &mut writer)
        .map_err(|_| StringError::ResultTooLarge)?;
    fmt::Write::write_str(&mut writer, &text[first_end..])
        .map_err(|_| StringError::ResultTooLarge)?;
    Ok(writer.written)
}

pub fn equals_ignore_case(
    left: &str,
    right: &str,
    scratch: &mut [u8],
) -> Result<bool, StringError> {
    let expected = case_output_length(left, CaseMapping::Fold)?;
    if scratch.len() < expected {
        return Err(StringError::ResultTooLarge);
    }
    let written = write_case(left, CaseMapping::Fold, scratch)?;
    Ok(writeable::cmp_utf8(&CaseMapper::new().fold(right), &scratch[..written]).is_eq())
}

fn write_case_to(text: &str, mapping: CaseMapping, output: &mut impl fmt::Write) -> fmt::Result {
    let mapper = CaseMapper::new();
    let root = LanguageIdentifier::UNKNOWN;
    match mapping {
        CaseMapping::Lower => mapper.lowercase(text, &root).write_to(output),
        CaseMapping::Upper => mapper.uppercase(text, &root).write_to(output),
        CaseMapping::Fold => mapper.fold(text).write_to(output),
    }
}

#[derive(Debug, Clone, Copy)]
struct FoldBoundary {
    folded_offset: usize,
    original_offset: usize,
}

struct FoldedText {
    text: String,
    boundaries: Vec<FoldBoundary>,
}

impl FoldedText {
    fn new(text: &str) -> Result<Self, StringError> {
        let folded_length = case_output_length(text, CaseMapping::Fold)?;
        let mut folded = String::new();
        folded
            .try_reserve_exact(folded_length)
            .map_err(|_| StringError::ResultTooLarge)?;
        let count = grapheme_count(text);
        let mut boundaries = Vec::new();
        boundaries
            .try_reserve_exact(checked_add(count, 1)?)
            .map_err(|_| StringError::ResultTooLarge)?;
        boundaries.push(FoldBoundary {
            folded_offset: 0,
            original_offset: 0,
        });

        let mut grapheme_boundaries = grapheme_boundaries(text);
        let mut start = grapheme_boundaries.next().unwrap_or(0);
        for end in grapheme_boundaries {
            write_case_to(&text[start..end], CaseMapping::Fold, &mut folded)
                .map_err(|_| StringError::ResultTooLarge)?;
            boundaries.push(FoldBoundary {
                folded_offset: folded.len(),
                original_offset: end,
            });
            start = end;
        }
        debug_assert_eq!(folded.len(), folded_length);
        Ok(Self {
            text: folded,
            boundaries,
        })
    }
}

fn folded_string(text: &str) -> Result<String, StringError> {
    Ok(FoldedText::new(text)?.text)
}

pub fn replacement_output_length(
    text: &str,
    search: &str,
    replacement: &str,
) -> Result<usize, StringError> {
    let mut length = text.len();
    for _ in separate_matches(text, search) {
        length = length
            .checked_sub(search.len())
            .and_then(|length| length.checked_add(replacement.len()))
            .ok_or(StringError::ResultTooLarge)?;
    }
    Ok(length)
}

pub fn write_replacement(
    text: &str,
    search: &str,
    replacement: &str,
    output: &mut [u8],
) -> Result<usize, StringError> {
    let mut writer = ByteWriter::new(output);
    let mut cursor = 0usize;
    for found in separate_matches(text, search) {
        writer.write(&text.as_bytes()[cursor..found.start])?;
        writer.write(replacement.as_bytes())?;
        cursor = found.end;
    }
    writer.write(&text.as_bytes()[cursor..])?;
    Ok(writer.written)
}

pub fn repetition_output_length(text: &str, count: i64) -> Result<usize, StringError> {
    if count < 0 {
        return Err(StringError::RepetitionCountNegative);
    }
    checked_mul(
        text.len(),
        usize::try_from(count).map_err(|_| StringError::ResultTooLarge)?,
    )
}

pub fn write_repetition(text: &str, count: i64, output: &mut [u8]) -> Result<usize, StringError> {
    let count = usize::try_from(count).map_err(|_| StringError::RepetitionCountNegative)?;
    let mut writer = ByteWriter::new(output);
    for _ in 0..count {
        writer.write(text.as_bytes())?;
    }
    Ok(writer.written)
}

pub fn padding_output_length(
    text: &str,
    target_length: i64,
    padding: &str,
) -> Result<usize, StringError> {
    let target = usize::try_from(target_length).map_err(|_| StringError::PaddingLengthNegative)?;
    let current = grapheme_count(text);
    if target <= current {
        return Ok(text.len());
    }
    let padding_count = grapheme_count(padding);
    if padding_count == 0 {
        return Err(StringError::PaddingTextEmpty);
    }
    let required = target - current;
    let whole_repetitions = required / padding_count;
    let remainder = required % padding_count;
    let remainder_bytes = grapheme_prefix_byte_length(padding, remainder);
    checked_add(
        text.len(),
        checked_add(
            checked_mul(padding.len(), whole_repetitions)?,
            remainder_bytes,
        )?,
    )
}

pub fn write_padding(
    text: &str,
    target_length: i64,
    padding: &str,
    side: PadSide,
    output: &mut [u8],
) -> Result<usize, StringError> {
    let target = usize::try_from(target_length).map_err(|_| StringError::PaddingLengthNegative)?;
    let current = grapheme_count(text);
    if target <= current {
        let mut writer = ByteWriter::new(output);
        writer.write(text.as_bytes())?;
        return Ok(writer.written);
    }
    let padding_count = grapheme_count(padding);
    if padding_count == 0 {
        return Err(StringError::PaddingTextEmpty);
    }
    let required = target - current;
    let whole_repetitions = required / padding_count;
    let remainder_bytes = grapheme_prefix_byte_length(padding, required % padding_count);
    let mut writer = ByteWriter::new(output);
    if matches!(side, PadSide::End) {
        writer.write(text.as_bytes())?;
    }
    for _ in 0..whole_repetitions {
        writer.write(padding.as_bytes())?;
    }
    writer.write(&padding.as_bytes()[..remainder_bytes])?;
    if matches!(side, PadSide::Start) {
        writer.write(text.as_bytes())?;
    }
    Ok(writer.written)
}

fn grapheme_prefix_byte_length(text: &str, count: usize) -> usize {
    grapheme_boundaries(text).nth(count).unwrap_or(text.len())
}

#[derive(Default)]
struct CountingWriter {
    length: usize,
}

impl fmt::Write for CountingWriter {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        self.length = self.length.checked_add(value.len()).ok_or(fmt::Error)?;
        Ok(())
    }
}

struct SliceWriter<'a> {
    output: &'a mut [u8],
    written: usize,
}

impl<'a> SliceWriter<'a> {
    fn new(output: &'a mut [u8]) -> Self {
        Self { output, written: 0 }
    }
}

impl fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let end = self.written.checked_add(value.len()).ok_or(fmt::Error)?;
        let destination = self.output.get_mut(self.written..end).ok_or(fmt::Error)?;
        destination.copy_from_slice(value.as_bytes());
        self.written = end;
        Ok(())
    }
}

struct ByteWriter<'a> {
    output: &'a mut [u8],
    written: usize,
}

impl<'a> ByteWriter<'a> {
    fn new(output: &'a mut [u8]) -> Self {
        Self { output, written: 0 }
    }

    fn write(&mut self, value: &[u8]) -> Result<(), StringError> {
        let end = self
            .written
            .checked_add(value.len())
            .ok_or(StringError::ResultTooLarge)?;
        let destination = self
            .output
            .get_mut(self.written..end)
            .ok_or(StringError::ResultTooLarge)?;
        destination.copy_from_slice(value);
        self.written = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    fn transformed(text: &str, mapping: CaseMapping) -> String {
        let mut output = vec![0; case_output_length(text, mapping).expect("case length")];
        let written = write_case(text, mapping, &mut output).unwrap();
        String::from_utf8(output[..written].to_vec()).unwrap()
    }

    fn replaced(text: &str, search: &str, replacement: &str) -> String {
        let mut output = vec![0; replacement_output_length(text, search, replacement).unwrap()];
        let written = write_replacement(text, search, replacement, &mut output).unwrap();
        String::from_utf8(output[..written].to_vec()).unwrap()
    }

    #[test]
    fn counts_unicode_extended_grapheme_clusters() {
        assert_eq!(grapheme_count(""), 0);
        assert_eq!(grapheme_count("abc"), 3);
        assert_eq!(grapheme_count("e\u{301}"), 1);
        assert_eq!(grapheme_count("👍🏾"), 1);
        assert_eq!(grapheme_count("🇿🇲"), 1);
        assert_eq!(grapheme_count("👨‍👩‍👧‍👦"), 1);
    }

    #[test]
    fn walks_the_clusters_that_grapheme_count_counts() {
        for text in [
            "",
            "abc",
            "a\r\nb",
            "e\u{301}x",
            "👍🏾🇿🇲a",
            "👨‍👩‍👧‍👦日",
            "a\u{301}\u{302}",
        ] {
            let mut clusters = Vec::new();
            let mut start = 0;
            while start < text.len() {
                let end = grapheme_boundary_after(text, start);
                assert!(end > start, "{text:?} advances from {start}");
                clusters.push(text_between(text, start, end));
                start = end;
            }
            assert_eq!(clusters.len(), grapheme_count(text), "{text:?}");
            assert_eq!(clusters.concat(), text);
        }
        assert_eq!(grapheme_boundary_after("a\r\nb", 1), 3);
        assert_eq!(grapheme_boundary_after("abc", 3), 3);
        assert_eq!(grapheme_boundary_after("日", 1), 3);
        assert_eq!(text_between("日本", 1, 3), "");
        assert_eq!(text_between("日本", 3, 6), "本");
    }

    #[test]
    fn measures_terminal_cells_per_grapheme_cluster() {
        assert_eq!(display_width(""), 0);
        assert_eq!(display_width("Doria"), 5);
        // Control characters, tab and newline included, are not drawn.
        assert_eq!(display_width("a\tb\r\n\u{7f}"), 2);
        // A combining mark joins its base; on its own it is still not drawn.
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("\u{301}"), 0);
        // East Asian Wide and Fullwidth take two cells, Halfwidth one.
        assert_eq!(display_width("日本語"), 6);
        assert_eq!(display_width("한국어"), 6);
        assert_eq!(display_width("\u{1100}\u{1161}\u{11a8}"), 2);
        assert_eq!(display_width("ＡＢ"), 4);
        assert_eq!(display_width("ｱｲ"), 2);
        // Ambiguous characters take one cell.
        assert_eq!(display_width("±·Ω"), 3);
        // Emoji shown as emoji take two cells, whatever joins them.
        assert_eq!(display_width("👍"), 2);
        assert_eq!(display_width("👍🏾"), 2);
        assert_eq!(display_width("🇿🇲"), 2);
        assert_eq!(display_width("👨‍👩‍👧‍👦"), 2);
        // A text-style emoji takes one cell until U+FE0F asks for the emoji.
        assert_eq!(display_width("\u{2764}"), 1);
        assert_eq!(display_width("\u{2764}\u{fe0f}"), 2);
        // Format and default ignorable characters are not drawn.
        assert_eq!(display_width("a\u{200b}b\u{200d}c\u{00ad}\u{2060}"), 3);
        assert_eq!(display_width("\u{2028}\u{2029}"), 0);
        // ASCII and the general path agree.
        assert_eq!(display_width("a b"), display_width("a b\u{301}"));
    }

    #[test]
    fn trims_unicode_white_space_without_removing_format_characters() {
        let text = "\u{00a0}\u{2003}\t Doria \r\n\u{200b}";
        let range = trim_range(text, TrimMode::Both);
        assert_eq!(&text[range], "Doria \r\n\u{200b}");
        assert_eq!(
            &text[trim_range(text, TrimMode::Start)],
            "Doria \r\n\u{200b}"
        );
        assert_eq!(&text[trim_range(text, TrimMode::End)], text);
    }

    #[test]
    fn maps_case_with_default_unicode_rules() {
        assert_eq!(transformed("DÓRIA ΣΟΣ", CaseMapping::Lower), "dória σος");
        assert_eq!(transformed("Straße", CaseMapping::Upper), "STRASSE");
        assert_eq!(transformed("İ", CaseMapping::Lower), "i\u{307}");
        assert_eq!(transformed("👍🏾", CaseMapping::Upper), "👍🏾");
    }

    #[test]
    fn maps_only_the_first_grapheme_with_default_unicode_rules() {
        let text = "ßTRASSE";
        let mut output = vec![0; first_case_output_length(text, CaseMapping::Upper).unwrap()];
        let written = write_first_case(text, CaseMapping::Upper, &mut output).unwrap();
        assert_eq!(
            core::str::from_utf8(&output[..written]).unwrap(),
            "SSTRASSE"
        );

        let text = "İSTANBUL";
        let mut output = vec![0; first_case_output_length(text, CaseMapping::Lower).unwrap()];
        let written = write_first_case(text, CaseMapping::Lower, &mut output).unwrap();
        assert_eq!(
            core::str::from_utf8(&output[..written]).unwrap(),
            "i\u{307}STANBUL"
        );
    }

    #[test]
    fn compares_using_full_default_case_folding_without_normalization() {
        let mut scratch =
            vec![0; case_output_length("Straße", CaseMapping::Fold).expect("fold length")];
        assert!(equals_ignore_case("Straße", "STRASSE", &mut scratch).unwrap());
        let mut scratch =
            vec![0; case_output_length("é", CaseMapping::Fold).expect("fold length")];
        assert!(equals_ignore_case("é", "É", &mut scratch).unwrap());
        assert!(!equals_ignore_case("é", "e\u{301}", &mut scratch).unwrap());
    }

    #[test]
    fn searches_only_at_grapheme_boundaries() {
        assert_eq!(first_index_of("a👍🏾b", "👍🏾"), Some(1));
        assert_eq!(last_index_of("a👍🏾a👍🏾", "👍🏾"), Some(3));
        assert_eq!(first_index_of("e\u{301}", "\u{301}"), None);
        assert_eq!(first_index_of("abc", ""), Some(0));
        assert_eq!(last_index_of("abc", ""), Some(3));
        assert!(contains("", ""));
        assert!(starts_with("abc", ""));
        assert!(ends_with("abc", ""));
    }

    #[test]
    fn searches_with_full_case_folding_and_original_grapheme_indices() {
        assert_eq!(
            first_index_of_ignore_case("aStraße👍🏾", "STRASSE").unwrap(),
            Some(1)
        );
        assert_eq!(
            last_index_of_ignore_case("Straße x STRASSE", "straße").unwrap(),
            Some(9)
        );
        assert!(contains_ignore_case("Dória", "DÓR").unwrap());
        assert!(starts_with_ignore_case("Straße", "STRASS").unwrap());
        assert!(ends_with_ignore_case("aStraße", "STRASSE").unwrap());
        assert!(!contains_ignore_case("é", "e\u{301}").unwrap());
        assert_eq!(first_index_of_ignore_case("abc", "").unwrap(), Some(0));
        assert_eq!(last_index_of_ignore_case("abc", "").unwrap(), Some(3));
    }

    #[test]
    fn counts_non_overlapping_occurrences_and_empty_boundaries() {
        assert_eq!(count_occurrences("aaaa", "aa").unwrap(), 2);
        assert_eq!(count_occurrences("a👍🏾a👍🏾", "👍🏾").unwrap(), 2);
        assert_eq!(count_occurrences("abc", "").unwrap(), 4);
        assert_eq!(count_occurrences("", "").unwrap(), 1);
    }

    #[test]
    fn replaces_non_overlapping_boundary_aligned_matches() {
        assert_eq!(replaced("aaaa", "aa", "x"), "xx");
        assert_eq!(replaced("abc", "", "-"), "-a-b-c-");
        assert_eq!(replaced("", "", "-"), "-");
        assert_eq!(replaced("e\u{301}", "\u{301}", "x"), "e\u{301}");
    }

    #[test]
    fn splits_preserving_fields_or_into_graphemes() {
        let mut fields = Vec::new();
        split_fields("a,,b,", ",", |field| fields.push(field));
        assert_eq!(fields, ["a", "", "b", ""]);
        fields.clear();
        split_fields("👍🏾a", "", |field| fields.push(field));
        assert_eq!(fields, ["👍🏾", "a"]);
        fields.clear();
        split_fields("", "", |field| fields.push(field));
        assert!(fields.is_empty());
    }

    #[test]
    fn slices_in_grapheme_units_with_clamping() {
        let text = "a👍🏾bc";
        assert_eq!(&text[slice_range(text, 1, Some(2)).unwrap()], "👍🏾b");
        assert_eq!(&text[slice_range(text, -1, None).unwrap()], "c");
        assert_eq!(&text[slice_range(text, -9, Some(1)).unwrap()], "a");
        assert_eq!(&text[slice_range(text, 9, None).unwrap()], "");
        assert_eq!(
            slice_range(text, 0, Some(-1)),
            Err(StringError::SliceLengthNegative)
        );
    }

    #[test]
    fn repeats_and_pads_with_checked_grapheme_contracts() {
        let mut repeated = vec![0; repetition_output_length("👍🏾", 3).unwrap()];
        write_repetition("👍🏾", 3, &mut repeated).unwrap();
        assert_eq!(core::str::from_utf8(&repeated).unwrap(), "👍🏾👍🏾👍🏾");
        assert_eq!(
            repetition_output_length("x", -1),
            Err(StringError::RepetitionCountNegative)
        );

        let length = padding_output_length("ab", 5, "👍🏾.").unwrap();
        let mut padded = vec![0; length];
        write_padding("ab", 5, "👍🏾.", PadSide::End, &mut padded).unwrap();
        assert_eq!(core::str::from_utf8(&padded).unwrap(), "ab👍🏾.👍🏾");
        assert_eq!(
            padding_output_length("a", 2, ""),
            Err(StringError::PaddingTextEmpty)
        );
        assert_eq!(
            padding_output_length("a", -1, "."),
            Err(StringError::PaddingLengthNegative)
        );
    }

    #[test]
    fn checked_size_helpers_reject_overflow() {
        assert_eq!(checked_add(usize::MAX, 1), Err(StringError::ResultTooLarge));
        assert_eq!(checked_mul(usize::MAX, 2), Err(StringError::ResultTooLarge));
    }

    #[test]
    fn long_slice_uses_one_boundary_inventory_without_quadratic_rescans() {
        let text = "👍🏾a".repeat(20_000);
        let range = slice_range(&text, -3, Some(2)).unwrap();
        assert_eq!(&text[range], "a👍🏾");
    }

    /// Every boundary of the text is tried, which defines the search operations.
    /// The bytes are searched in practice, and must give the same matches.
    fn boundary_matches(text: &str, needle: &str) -> Vec<Match> {
        let boundaries = grapheme_boundaries(text).collect::<Vec<_>>();
        let mut matches = Vec::new();
        for (grapheme_index, start) in boundaries.iter().enumerate() {
            let end = start + needle.len();
            if text[*start..].starts_with(needle) && boundaries.contains(&end) {
                matches.push(Match {
                    grapheme_index,
                    byte_range: *start..end,
                });
            }
        }
        matches
    }

    fn assert_search_matches_boundary_walk(text: &str, needle: &str) {
        let matches = boundary_matches(text, needle);
        let context = alloc::format!("{text:?} {needle:?}");
        let index = |found: Option<&Match>| found.map(|found| found.grapheme_index);
        assert_eq!(
            first_index_of(text, needle),
            index(matches.first()),
            "{context}"
        );
        assert_eq!(
            last_index_of(text, needle),
            index(matches.last()),
            "{context}"
        );
        assert_eq!(contains(text, needle), !matches.is_empty(), "{context}");
        let first = matches.first().map(|found| found.byte_range.start);
        assert_eq!(starts_with(text, needle), first == Some(0), "{context}");
        let last = matches
            .iter()
            .any(|found| found.byte_range.end == text.len());
        assert_eq!(ends_with(text, needle), last, "{context}");

        let mut end = 0;
        let mut separate = matches.clone();
        separate.retain(|found| {
            let kept = found.byte_range.start >= end;
            end = if kept { found.byte_range.end } else { end };
            kept
        });
        assert_eq!(
            count_occurrences(text, needle),
            Ok(separate.len()),
            "{context}"
        );
        let mut replaced = String::new();
        let mut fields = Vec::new();
        let mut end = 0;
        for found in &separate {
            fields.push(&text[end..found.byte_range.start]);
            replaced += &text[end..found.byte_range.start];
            replaced += "é";
            end = found.byte_range.end;
        }
        fields.push(&text[end..]);
        replaced += &text[end..];
        let length = replacement_output_length(text, needle, "é").unwrap();
        let mut output = vec![0; length];
        assert_eq!(
            write_replacement(text, needle, "é", &mut output),
            Ok(length)
        );
        assert_eq!(output, replaced.as_bytes(), "{context}");
        if !needle.is_empty() {
            let mut split = Vec::new();
            split_fields(text, needle, |field| split.push(field));
            assert_eq!(split, fields, "{context}");
        }

        let folded = ignore_case_matches(text, needle).unwrap();
        let first = first_index_of_ignore_case(text, needle);
        assert_eq!(first, Ok(index(folded.first())), "{context}");
        let last = last_index_of_ignore_case(text, needle);
        assert_eq!(last, Ok(index(folded.last())), "{context}");
        assert_eq!(
            contains_ignore_case(text, needle),
            Ok(!folded.is_empty()),
            "{context}"
        );
        let start = folded
            .first()
            .is_some_and(|found| found.byte_range.start == 0);
        assert_eq!(
            starts_with_ignore_case(text, needle),
            Ok(start),
            "{context}"
        );
        let end = folded
            .iter()
            .any(|found| found.byte_range.end == text.len());
        assert_eq!(ends_with_ignore_case(text, needle), Ok(end), "{context}");
    }

    /// Texts of a few characters that join and overlap, around every length at
    /// which the search changes its step.
    #[test]
    fn search_matches_the_boundary_walk_on_generated_text() {
        let alphabets: [&[&str]; 7] = [
            &["a", "b"],
            &["a", "A", "\r", "\n", "k"],
            &["e", "\u{301}", "é", "E", "\u{200D}"],
            &["π", "λ", "Σ", "ς", "a"],
            &["\u{1F1E6}", "\u{1F1E7}", "a"],
            &["\u{1F468}", "\u{200D}", "\u{1F469}", "\u{1F3FE}", "x"],
            &[
                "\u{1100}", "\u{1161}", "\u{11A8}", "\u{915}", "\u{94D}", "\u{600}", "\u{212A}",
            ],
        ];
        let mut state = 0x5eed_u64;
        let mut random = |limit: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % limit
        };
        for alphabet in alphabets {
            for length in (0..90).chain(0..90) {
                let characters = (0..length)
                    .map(|_| alphabet[random(alphabet.len())])
                    .collect::<Vec<_>>();
                let text = characters.concat();
                for _ in 0..6 {
                    let start = random(length + 1);
                    let end = (start + random(6)).min(length);
                    assert_search_matches_boundary_walk(&text, &characters[start..end].concat());
                }
                let absent = characters[..length / 2].concat() + "z";
                assert_search_matches_boundary_walk(&text, &absent);
            }
        }
    }

    /// Text that repeats part of the needle uses up the allowance for whole
    /// comparisons, and the search still finds the match after it.
    #[test]
    fn search_stays_correct_after_many_near_matches() {
        for (part, needle) in [
            ("a", "aaaaaaaaaaaaaaaabaaaaaaaaaaaaaaa"),
            ("é", "ééééééééaéééééééé"),
        ] {
            let text = part.repeat(2_000);
            assert!(!contains(&text, needle));
            let found = text.clone() + needle + &text;
            assert_eq!(first_index_of(&found, needle), Some(2_000));
            assert_eq!(count_occurrences(&found, needle), Ok(1));
        }
    }

    #[test]
    fn search_matches_the_boundary_walk() {
        // Each text pairs plain content with a construct where a byte match can
        // land inside a grapheme cluster: combining marks, CR LF, Hangul jamo,
        // an emoji ZWJ sequence, regional indicators, and a skin-tone modifier.
        let texts = [
            "",
            "a",
            "abc",
            "Doria performance foundation",
            "line\r\nbreak",
            "\r\n",
            "e\u{301}", // e + combining acute
            "e\u{301}e\u{301}",
            "cafe\u{301} au lait",
            "\u{1100}\u{1161}\u{11A8}",    // Hangul L V T
            "\u{1F468}\u{200D}\u{1F469}",  // ZWJ sequence
            "\u{1F1E6}\u{1F1E7}\u{1F1E8}", // regional indicators
            "👍🏾a👍🏾",
            "Doria πλατφόρμα performance τέλος",
            "aaa",
            "ababab",
        ];
        let needles = [
            "",
            "a",
            "aa",
            "ab",
            "e",
            "\u{301}", // a bare combining mark
            "e\u{301}",
            "\r",
            "\n",
            "\r\n",
            "\u{1161}", // a bare Hangul vowel
            "\u{200D}", // a bare ZWJ
            "\u{1F469}",
            "\u{1F1E7}",
            "👍",
            "🏾",
            "performance",
            "πλατφόρμα",
            "absent",
        ];

        for text in texts {
            for needle in needles {
                assert_search_matches_boundary_walk(text, needle);
            }
        }
    }

    #[test]
    fn an_unaligned_occurrence_does_not_end_the_search() {
        assert_eq!(first_index_of("e\u{301}e", "e"), Some(1));
    }

    /// Decision 0103: a match beginning or ending inside a grapheme is not a
    /// match, and the empty needle is contained by every string.
    #[test]
    fn alignment_and_empty_needle_follow_the_record() {
        assert!(!contains("e\u{301}", "e"), "e alone splits the cluster");
        assert!(!starts_with("e\u{301}", "e"));
        assert!(!ends_with("e\u{301}", "\u{301}"));
        assert!(contains("e\u{301}", "e\u{301}"));
        for text in ["", "a", "e\u{301}", "\r\n"] {
            assert!(contains(text, ""));
            assert!(starts_with(text, ""));
            assert!(ends_with(text, ""));
        }
    }
}
