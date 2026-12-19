//! The Unicode data the operations of this crate read, as plain ranges and
//! mappings. A runtime that carries Unicode as data, PHP output's, is
//! generated from these, so it reads the same Unicode data native code
//! does (Decision 0148, amendment of 2026-12-18: generated grapheme tables).

use alloc::string::String;
use alloc::vec::Vec;

use icu_casemap::CaseMapper;
use icu_locale_core::LanguageIdentifier;
use icu_properties::{
    props::{
        CaseIgnorable, Cased, ChangesWhenCasefolded, ChangesWhenLowercased, ChangesWhenTitlecased,
        ChangesWhenUppercased, DefaultIgnorableCodePoint, EastAsianWidth, Emoji, EmojiPresentation,
        ExtendedPictographic, GeneralCategory, GraphemeClusterBreak, IndicConjunctBreak,
        WhiteSpace,
    },
    CodePointMapData, CodePointSetData, CodePointSetDataBorrowed,
};
use writeable::Writeable;

/// Inclusive code point ranges, in order.
pub type Ranges = Vec<(u32, u32)>;

/// Inclusive code point ranges with a value each, in order; code points in
/// no range have the value 0.
pub type ValuedRanges = Vec<(u32, u32, u8)>;

/// Code points whose case mapping is not the code point itself, with the
/// text they map to, in code point order.
pub type Mapping = Vec<(u32, String)>;

/// `Grapheme_Cluster_Break` values as [`Tables::grapheme_break`] numbers
/// them; every other code point is `Other`.
pub mod grapheme_break {
    pub const OTHER: u8 = 0;
    pub const CONTROL: u8 = 1;
    pub const CR: u8 = 2;
    pub const EXTEND: u8 = 3;
    pub const L: u8 = 4;
    pub const LF: u8 = 5;
    pub const LV: u8 = 6;
    pub const LVT: u8 = 7;
    pub const T: u8 = 8;
    pub const V: u8 = 9;
    pub const SPACING_MARK: u8 = 10;
    pub const PREPEND: u8 = 11;
    pub const REGIONAL_INDICATOR: u8 = 12;
    pub const ZWJ: u8 = 13;
}

/// `Indic_Conjunct_Break` values as [`Tables::conjunct_break`] numbers
/// them; every other code point is `None`.
pub mod conjunct_break {
    pub const NONE: u8 = 0;
    pub const CONSONANT: u8 = 1;
    pub const EXTEND: u8 = 2;
    pub const LINKER: u8 = 3;
}

/// Everything grapheme segmentation, display width, trimming and case
/// mapping read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tables {
    pub unicode_version: &'static str,
    pub grapheme_break: ValuedRanges,
    pub extended_pictographic: Ranges,
    pub conjunct_break: ValuedRanges,
    /// Characters [`crate::grapheme_display_width`] does not draw.
    pub not_drawn: Ranges,
    /// East Asian Wide and Fullwidth characters.
    pub wide: Ranges,
    pub emoji: Ranges,
    pub emoji_presentation: Ranges,
    pub white_space: Ranges,
    /// `Cased` and `Case_Ignorable`, which decide a final sigma.
    pub cased: Ranges,
    pub case_ignorable: Ranges,
    /// Full lowercase, uppercase and case folding of each code point in the
    /// root locale. Lowercase maps U+03A3 to σ; a final sigma's ς follows
    /// from `cased` and `case_ignorable`.
    pub lower: Mapping,
    pub upper: Mapping,
    pub fold: Mapping,
}

pub fn tables() -> Tables {
    let breaks = CodePointMapData::<GraphemeClusterBreak>::new();
    let grapheme_break = valued(breaks.iter_ranges().filter_map(|range| {
        let value = match range.value {
            GraphemeClusterBreak::Control => grapheme_break::CONTROL,
            GraphemeClusterBreak::CR => grapheme_break::CR,
            GraphemeClusterBreak::Extend => grapheme_break::EXTEND,
            GraphemeClusterBreak::L => grapheme_break::L,
            GraphemeClusterBreak::LF => grapheme_break::LF,
            GraphemeClusterBreak::LV => grapheme_break::LV,
            GraphemeClusterBreak::LVT => grapheme_break::LVT,
            GraphemeClusterBreak::T => grapheme_break::T,
            GraphemeClusterBreak::V => grapheme_break::V,
            GraphemeClusterBreak::SpacingMark => grapheme_break::SPACING_MARK,
            GraphemeClusterBreak::Prepend => grapheme_break::PREPEND,
            GraphemeClusterBreak::RegionalIndicator => grapheme_break::REGIONAL_INDICATOR,
            GraphemeClusterBreak::ZWJ => grapheme_break::ZWJ,
            _ => return None,
        };
        Some((*range.range.start(), *range.range.end(), value))
    }));
    let conjunct = CodePointMapData::<IndicConjunctBreak>::new();
    let conjunct_break = valued(conjunct.iter_ranges().filter_map(|range| {
        let value = match range.value {
            IndicConjunctBreak::Consonant => conjunct_break::CONSONANT,
            IndicConjunctBreak::Extend => conjunct_break::EXTEND,
            IndicConjunctBreak::Linker => conjunct_break::LINKER,
            _ => return None,
        };
        Some((*range.range.start(), *range.range.end(), value))
    }));
    let categories = CodePointMapData::<GeneralCategory>::new();
    let ignorable = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    let not_drawn = merged(
        categories
            .iter_ranges()
            .filter(|range| {
                matches!(
                    range.value,
                    GeneralCategory::Control
                        | GeneralCategory::LineSeparator
                        | GeneralCategory::ParagraphSeparator
                        | GeneralCategory::Format
                        | GeneralCategory::NonspacingMark
                        | GeneralCategory::EnclosingMark
                )
            })
            .map(|range| (*range.range.start(), *range.range.end()))
            .chain(set(&ignorable)),
    );
    let widths = CodePointMapData::<EastAsianWidth>::new();
    let wide = merged(
        widths
            .iter_ranges()
            .filter(|range| {
                matches!(
                    range.value,
                    EastAsianWidth::Wide | EastAsianWidth::Fullwidth
                )
            })
            .map(|range| (*range.range.start(), *range.range.end())),
    );
    let root = LanguageIdentifier::UNKNOWN;
    let mapper = CaseMapper::new();
    // A code point whose full mapping differs from it can still equal its
    // own canonical decomposition mapped (U+01F0 folds to j and a caron,
    // which is its decomposition), so no single Changes_When_* property
    // lists every one: the union of them does.
    let changing = merged(
        [
            CodePointSetData::new::<ChangesWhenLowercased>(),
            CodePointSetData::new::<ChangesWhenUppercased>(),
            CodePointSetData::new::<ChangesWhenTitlecased>(),
            CodePointSetData::new::<ChangesWhenCasefolded>(),
        ]
        .iter()
        .flat_map(set),
    );
    let mapping = |map: &dyn Fn(&str) -> String| -> Mapping {
        let mut mapping = Vec::new();
        for &(start, end) in &changing {
            for code_point in start..=end {
                let Some(character) = char::from_u32(code_point) else {
                    continue;
                };
                let mut source = [0; 4];
                let source = character.encode_utf8(&mut source);
                let mapped = map(source);
                if mapped != *source {
                    mapping.push((code_point, mapped));
                }
            }
        }
        mapping
    };
    let lower = mapping(&|text| mapper.lowercase(text, &root).write_to_string().into_owned());
    let upper = mapping(&|text| mapper.uppercase(text, &root).write_to_string().into_owned());
    let fold = mapping(&|text| mapper.fold(text).write_to_string().into_owned());
    Tables {
        unicode_version: crate::UNICODE_VERSION,
        grapheme_break,
        extended_pictographic: set(&CodePointSetData::new::<ExtendedPictographic>()),
        conjunct_break,
        not_drawn,
        wide,
        emoji: set(&CodePointSetData::new::<Emoji>()),
        emoji_presentation: set(&CodePointSetData::new::<EmojiPresentation>()),
        white_space: set(&CodePointSetData::new::<WhiteSpace>()),
        cased: set(&CodePointSetData::new::<Cased>()),
        case_ignorable: set(&CodePointSetData::new::<CaseIgnorable>()),
        lower,
        upper,
        fold,
    }
}

fn set(data: &CodePointSetDataBorrowed<'static>) -> Ranges {
    data.iter_ranges()
        .map(|range| (*range.start(), *range.end()))
        .collect()
}

/// Sorted ranges with adjacent and overlapping ones joined.
fn merged(ranges: impl Iterator<Item = (u32, u32)>) -> Ranges {
    let mut ranges = ranges.collect::<Vec<_>>();
    ranges.sort_unstable();
    let mut joined: Ranges = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match joined.last_mut() {
            Some((_, last)) if start <= last.saturating_add(1) => *last = (*last).max(end),
            _ => joined.push((start, end)),
        }
    }
    joined
}

/// Valued ranges in order, adjacent ranges of one value joined.
fn valued(ranges: impl Iterator<Item = (u32, u32, u8)>) -> ValuedRanges {
    let mut joined: ValuedRanges = Vec::new();
    for (start, end, value) in ranges {
        match joined.last_mut() {
            Some((_, last, previous)) if *previous == value && start == last.saturating_add(1) => {
                *last = end;
            }
            _ => joined.push((start, end, value)),
        }
    }
    joined
}
