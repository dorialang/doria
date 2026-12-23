//! Text search by grapheme cluster.
//!
//! Bytes are searched first, and boundaries are checked only where the needle
//! occurs, so text without a match is never segmented.

use alloc::boxed::Box;
use core::iter::{self, Peekable};

use icu_properties::props::GraphemeClusterBreak;
use icu_properties::CodePointMapData;
use icu_segmenter::iterators::GraphemeClusterBreakIterator;
use icu_segmenter::scaffold::Utf8;
use icu_segmenter::GraphemeClusterSegmenter;

/// The occurrences of `needle` that begin and end between clusters, by their
/// first byte and from left to right. They may overlap. An empty needle occurs
/// at every boundary.
#[inline]
pub(crate) fn aligned_matches<'a>(text: &'a str, needle: &'a str) -> Matches<'a> {
    Matches {
        occurrences: Occurrences::new(text, needle),
        starts: Boundaries::new(text),
        ends: Boundaries::new(text),
    }
}

pub(crate) struct Matches<'a> {
    occurrences: Occurrences<'a>,
    starts: Boundaries<'a>,
    ends: Boundaries<'a>,
}

impl Matches<'_> {
    /// Leaves out the matches that begin before `offset`.
    pub(crate) fn skip_to(&mut self, offset: usize) {
        self.occurrences.next = self.occurrences.next.max(offset);
    }

    #[inline(always)]
    fn find_next(&mut self) -> Option<usize> {
        loop {
            let start = self.occurrences.next()?;
            let end = start + self.occurrences.needle.len();
            if self.starts.contain(start) && self.ends.contain(end) {
                return Some(start);
            }
        }
    }
}

impl Iterator for Matches<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        self.find_next()
    }
}

/// Whether there is a match. Most searches ask only this, so the search is
/// compiled into it and keeps its state in registers.
pub(crate) fn has_aligned_match(text: &str, needle: &str) -> bool {
    aligned_matches(text, needle).find_next().is_some()
}

/// The boundaries between clusters, asked for from left to right.
struct Boundaries<'a> {
    text: &'a str,
    /// The boundaries from a certain one on, once a walk was needed.
    walk: Option<Box<Walk<'a>>>,
}

struct Walk<'a> {
    from: usize,
    boundaries: Peekable<GraphemeClusterBreakIterator<'static, 'a, Utf8>>,
}

impl<'a> Boundaries<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, walk: None }
    }

    #[inline]
    fn contain(&mut self, offset: usize) -> bool {
        boundary_between(self.text, offset).unwrap_or_else(|| self.walk_to(offset))
    }

    /// One walk serves every offset, so a long cluster is not walked again for
    /// each occurrence in it.
    #[cold]
    fn walk_to(&mut self, offset: usize) -> bool {
        let text = self.text;
        let walk = self.walk.get_or_insert_with(|| {
            let from = certain_boundary_before(text, offset);
            let boundaries = GraphemeClusterSegmenter::new().segment_str(&text[from..]);
            Box::new(Walk {
                from,
                boundaries: boundaries.peekable(),
            })
        });
        let offset = offset - walk.from;
        while walk.boundaries.next_if(|passed| *passed < offset).is_some() {}
        walk.boundaries.peek() == Some(&offset)
    }
}

/// Whether `offset`, a character boundary, is also one between clusters.
pub(crate) fn is_grapheme_boundary(text: &str, offset: usize) -> bool {
    Boundaries::new(text).contain(offset)
}

/// Whether `offset` is a boundary, when the characters beside it settle that.
///
/// Two ASCII characters join only as CR LF. Every other UAX #29 rule that joins
/// two characters requires one of them to have a break property other than
/// `Other`, so between two `Other` characters there is always a boundary, and
/// the clusters after it do not depend on the text before it. Latin, Greek,
/// Cyrillic and CJK letters are all `Other`.
#[inline]
fn boundary_between(text: &str, offset: usize) -> Option<bool> {
    let bytes = text.as_bytes();
    if offset == 0 || offset == bytes.len() {
        return Some(true);
    }
    let (before, after) = (bytes[offset - 1], bytes[offset]);
    if before.is_ascii() && after.is_ascii() {
        return Some((before, after) != (b'\r', b'\n'));
    }
    let before = text[..offset].chars().next_back()?;
    let after = text[offset..].chars().next()?;
    let breaks = CodePointMapData::<GraphemeClusterBreak>::new();
    (breaks.get(before) == GraphemeClusterBreak::Other
        && breaks.get(after) == GraphemeClusterBreak::Other)
        .then_some(true)
}

fn certain_boundary_before(text: &str, offset: usize) -> usize {
    text[..offset]
        .char_indices()
        .rev()
        .map(|(start, _)| start)
        .find(|start| boundary_between(text, *start) == Some(true))
        .unwrap_or(0)
}

/// The places where the bytes of `needle` occur in `text`. An empty needle
/// occurs before every character and at the end.
struct Occurrences<'a> {
    text: &'a str,
    needle: &'a str,
    /// The first place not searched yet.
    next: usize,
    /// Two bytes of the needle, by position. Text is compared with the whole
    /// needle only where both match.
    probes: [usize; 2],
    /// How many bytes such comparisons may still take before the search is
    /// left to the standard library, whose time stays in proportion to the text.
    allowance: usize,
}

impl<'a> Occurrences<'a> {
    fn new(text: &'a str, needle: &'a str) -> Self {
        // The first byte of a character that takes several is shared by most of
        // its alphabet, and the last is not.
        let last = needle.len().saturating_sub(1);
        let first = needle
            .chars()
            .next()
            .map_or(0, |first| first.len_utf8() - 1);
        Self {
            text,
            needle,
            next: 0,
            probes: [if first == last { 0 } else { first }, last],
            allowance: text.len().saturating_mul(4).saturating_add(256),
        }
    }

    #[inline(always)]
    fn next(&mut self) -> Option<usize> {
        let found = if self.needle.is_empty() {
            (self.next..=self.text.len()).find(|index| self.text.is_char_boundary(*index))
        } else {
            self.find()
        };
        self.next = found.map_or(self.text.len() + 1, |found| found + 1);
        found
    }

    #[inline(always)]
    fn find(&mut self) -> Option<usize> {
        // The places left, which end where the needle no longer fits.
        let end = (self.text.len() + 1).checked_sub(self.needle.len())?;
        let left = end.saturating_sub(self.next);
        if left >= WIDE {
            self.find_in_blocks::<WIDE, Wide>(end)
        } else if left >= 8 {
            self.find_in_blocks::<8, u64>(end)
        } else {
            (self.next..end).find(|place| self.occurs_at(*place))
        }
    }

    /// Needs at least one whole block between `next` and `end`.
    #[inline(always)]
    fn find_in_blocks<const PLACES: usize, Bytes: Block<PLACES>>(
        &mut self,
        end: usize,
    ) -> Option<usize> {
        let (text, needle) = (self.text.as_bytes(), self.needle.as_bytes());
        let next = self.next;
        let [first, last] = self.probes;
        let (firsts, lasts) = (&text[first..][..end], &text[last..][..end]);
        let (first, last) = (Bytes::repeat(needle[first]), Bytes::repeat(needle[last]));
        let hits =
            |firsts, lasts| Bytes::hits(Bytes::read(firsts), first, Bytes::read(lasts), last);

        let mut start = next;
        let blocks = iter::zip(
            firsts[next..].as_chunks::<PLACES>().0,
            lasts[next..].as_chunks::<PLACES>().0,
        );
        for (firsts, lasts) in blocks {
            let hits = hits(firsts, lasts);
            if hits != 0 {
                if let Some(found) = self.first_among::<PLACES, Bytes>(start, hits) {
                    return Some(found);
                }
            }
            start += PLACES;
        }
        // The last block ends at the last place and may repeat some.
        if start == end {
            return None;
        }
        let start = end - PLACES;
        let hits = hits(firsts.last_chunk()?, lasts.last_chunk()?);
        self.first_among::<PLACES, Bytes>(start, hits)
    }

    /// The first occurrence at one of the `hits` in the block at `start`.
    #[inline(always)]
    fn first_among<const PLACES: usize, Bytes: Block<PLACES>>(
        &mut self,
        start: usize,
        mut hits: u64,
    ) -> Option<usize> {
        while hits != 0 {
            let place = start + (hits.trailing_zeros() / Bytes::BITS_PER_PLACE) as usize;
            if self.occurs_at(place) {
                return Some(place);
            }
            if self.allowance < self.needle.len() {
                return self.find_from(place);
            }
            self.allowance -= self.needle.len();
            hits &= hits - 1;
        }
        None
    }

    #[cold]
    fn find_from(&self, place: usize) -> Option<usize> {
        let place = (place..).find(|place| self.text.is_char_boundary(*place))?;
        Some(place + self.text[place..].find(self.needle)?)
    }

    #[inline]
    fn occurs_at(&self, start: usize) -> bool {
        self.text.as_bytes()[start..].starts_with(self.needle.as_bytes())
    }
}

/// Consecutive bytes that are compared together.
trait Block<const PLACES: usize>: Copy {
    /// How far apart the bits of two neighboring places are in `hits`.
    const BITS_PER_PLACE: u32;

    fn read(text: &[u8; PLACES]) -> Self;

    fn repeat(byte: u8) -> Self;

    /// One bit for each place where `firsts` equals `first` and `lasts` equals
    /// `last`, the first place lowest. A place after a hit may be reported
    /// although it is none.
    fn hits(firsts: Self, first: Self, lasts: Self, last: Self) -> u64;
}

/// One in every byte.
const EACH: u64 = u64::MAX / 255;

impl Block<8> for u64 {
    const BITS_PER_PLACE: u32 = 8;

    #[inline(always)]
    fn read(text: &[u8; 8]) -> Self {
        u64::from_le_bytes(*text)
    }

    #[inline(always)]
    fn repeat(byte: u8) -> Self {
        EACH * u64::from(byte)
    }

    #[inline(always)]
    fn hits(firsts: Self, first: Self, lasts: Self, last: Self) -> u64 {
        // A byte is zero where both are equal, and only a zero byte, or one
        // above it, borrows into its highest bit.
        let unequal = (firsts ^ first) | (lasts ^ last);
        unequal.wrapping_sub(EACH) & !unequal & (EACH << 7)
    }
}

/// The most bytes compared together.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const WIDE: usize = 16;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const WIDE: usize = 8;

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::__m128i as Wide;

#[cfg(target_arch = "x86_64")]
impl Block<WIDE> for Wide {
    const BITS_PER_PLACE: u32 = 1;

    #[inline(always)]
    fn read(text: &[u8; WIDE]) -> Self {
        // SAFETY: every x86-64 processor has SSE2, and the array is 16 bytes.
        unsafe { core::arch::x86_64::_mm_loadu_si128(text.as_ptr().cast()) }
    }

    #[inline(always)]
    fn repeat(byte: u8) -> Self {
        // SAFETY: every x86-64 processor has SSE2.
        unsafe { core::arch::x86_64::_mm_set1_epi8(byte as i8) }
    }

    #[inline(always)]
    fn hits(firsts: Self, first: Self, lasts: Self, last: Self) -> u64 {
        use core::arch::x86_64::*;
        // SAFETY: every x86-64 processor has SSE2.
        let hits = unsafe {
            _mm_movemask_epi8(_mm_and_si128(
                _mm_cmpeq_epi8(firsts, first),
                _mm_cmpeq_epi8(lasts, last),
            ))
        };
        u64::from(hits as u32)
    }
}

#[cfg(target_arch = "aarch64")]
use core::arch::aarch64::uint8x16_t as Wide;

#[cfg(target_arch = "aarch64")]
impl Block<WIDE> for Wide {
    const BITS_PER_PLACE: u32 = 4;

    #[inline(always)]
    fn read(text: &[u8; WIDE]) -> Self {
        // SAFETY: every supported AArch64 target has NEON, and the array is 16
        // bytes.
        unsafe { core::arch::aarch64::vld1q_u8(text.as_ptr()) }
    }

    #[inline(always)]
    fn repeat(byte: u8) -> Self {
        // SAFETY: every supported AArch64 target has NEON.
        unsafe { core::arch::aarch64::vdupq_n_u8(byte) }
    }

    #[inline(always)]
    fn hits(firsts: Self, first: Self, lasts: Self, last: Self) -> u64 {
        use core::arch::aarch64::*;
        // SAFETY: every supported AArch64 target has NEON.
        let hits = unsafe {
            let hits = vandq_u8(vceqq_u8(firsts, first), vceqq_u8(lasts, last));
            // Each place keeps four of its eight bits.
            let narrow = vshrn_n_u16::<4>(vreinterpretq_u16_u8(hits));
            vget_lane_u64::<0>(vreinterpret_u64_u8(narrow))
        };
        hits & 0x8888_8888_8888_8888
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
use u64 as Wide;
