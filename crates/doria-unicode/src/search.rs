//! Text search by grapheme cluster.
//!
//! Bytes are searched first, and boundaries are checked only where the needle
//! occurs, so text without a match is never segmented.

use alloc::boxed::Box;
use core::iter::Peekable;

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

/// Whether there is a match. Most searches ask only this, and the first
/// occurrence or its absence usually settles it without any of the state that
/// [`Matches`] keeps for long clusters and frequent near matches.
pub(crate) fn has_aligned_match(text: &str, needle: &str) -> bool {
    settled_match(text, needle).unwrap_or_else(|| any_match(text, needle))
}

#[cold]
fn any_match(text: &str, needle: &str) -> bool {
    aligned_matches(text, needle).find_next().is_some()
}

/// How many near matches [`settled_match`] compares before it gives up.
const NEAR_MATCHES: usize = 2;

/// Whether there is a match, when the first occurrence of the needle's bytes
/// or their absence tells.
#[inline(always)]
fn settled_match(text: &str, needle: &str) -> Option<bool> {
    let (bytes, sought) = (text.as_bytes(), needle.as_bytes());
    if sought.len() > bytes.len() {
        return Some(false);
    }
    if sought.is_empty() || bytes.len() - sought.len() < WIDE {
        return None;
    }
    let probes = probes(sought);
    let mut next = 0;
    for _ in 0..NEAR_MATCHES {
        let Some(place) = candidate::<WIDE, Wide>(bytes, sought, probes, next) else {
            return Some(false);
        };
        if bytes[place..].starts_with(sought) {
            let settled =
                boundary_between(text, place)? && boundary_between(text, place + sought.len())?;
            return settled.then_some(true);
        }
        next = place + 1;
    }
    None
}

/// The two positions in the needle whose bytes are looked for: the last bytes
/// of its first and of its last character. The first byte of a character that
/// takes several is shared by most of its alphabet, and the last is not.
#[inline(always)]
fn probes(needle: &[u8]) -> [usize; 2] {
    let last = needle.len().saturating_sub(1);
    let lead = needle.first().map_or(0, |lead| lead.leading_ones());
    let first = (lead as usize).saturating_sub(1);
    [if first == last { 0 } else { first }, last]
}

/// The first place from `next` on where both probes match, so that the needle
/// may occur there. The places in the text have to fill at least one block.
#[inline(always)]
fn candidate<const PLACES: usize, Bytes: Block<PLACES>>(
    text: &[u8],
    needle: &[u8],
    [first, last]: [usize; 2],
    next: usize,
) -> Option<usize> {
    // The needle no longer fits at `end`.
    let end = text.len() - last;
    let lasts = &text[last..];
    let firsts = &text[first..][..end];
    let (first, last) = (Bytes::repeat(needle[first]), Bytes::repeat(needle[last]));
    let hits = |firsts, lasts| Bytes::hits(Bytes::read(firsts), first, Bytes::read(lasts), last);
    let place = |hits: u64| (hits.trailing_zeros() / Bytes::BITS_PER_PLACE) as usize;

    let (first_blocks, _) = firsts.get(next..)?.as_chunks::<PLACES>();
    let (last_blocks, _) = lasts.get(next..)?.as_chunks::<PLACES>();
    let last_blocks = &last_blocks[..first_blocks.len()];
    for index in 0..first_blocks.len() {
        let hits = hits(&first_blocks[index], &last_blocks[index]);
        if hits != 0 {
            return Some(next + index * PLACES + place(hits));
        }
    }
    // The last block ends at the last place and repeats some.
    let start = next + first_blocks.len() * PLACES;
    if start == end {
        return None;
    }
    let repeated = (start + PLACES - end) as u32;
    let hits = hits(firsts.last_chunk()?, lasts.last_chunk()?);
    let hits = hits >> (repeated * Bytes::BITS_PER_PLACE);
    (hits != 0).then(|| start + place(hits))
}

/// The place of the first `byte` in `bytes`.
pub(crate) fn find_byte(bytes: &[u8], byte: u8) -> Option<usize> {
    #[inline(always)]
    fn among<const PLACES: usize, Bytes: Block<PLACES>>(
        block: &[u8; PLACES],
        wanted: Bytes,
    ) -> Option<usize> {
        let block = Bytes::read(block);
        let hits = Bytes::hits(block, wanted, block, wanted);
        (hits != 0).then(|| (hits.trailing_zeros() / Bytes::BITS_PER_PLACE) as usize)
    }

    let Some(last) = bytes.last_chunk::<WIDE>() else {
        return bytes.iter().position(|found| *found == byte);
    };
    let wanted = Wide::repeat(byte);
    let (blocks, rest) = bytes.as_chunks::<WIDE>();
    for (index, block) in blocks.iter().enumerate() {
        if let Some(place) = among(block, wanted) {
            return Some(index * WIDE + place);
        }
    }
    if rest.is_empty() {
        return None;
    }
    // The last block repeats some places that hold no such byte.
    Some(bytes.len() - WIDE + among(last, wanted)?)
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
    let other = |character: Option<char>| {
        let breaks = CodePointMapData::<GraphemeClusterBreak>::new();
        character.is_some_and(|character| breaks.get(character) == GraphemeClusterBreak::Other)
    };
    // Every ASCII character that is not a control is `Other`.
    let settled = (matches!(before, b' '..=b'~') || other(text[..offset].chars().next_back()))
        && (matches!(after, b' '..=b'~') || other(text[offset..].chars().next()));
    settled.then_some(true)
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
        Self {
            text,
            needle,
            next: 0,
            probes: probes(needle.as_bytes()),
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
        let (text, needle) = (self.text.as_bytes(), self.needle.as_bytes());
        // The places left, which end where the needle no longer fits.
        let places = (text.len() + 1).checked_sub(needle.len())?;
        let mut next = self.next;
        loop {
            let place = if places >= WIDE {
                candidate::<WIDE, Wide>(text, needle, self.probes, next)
            } else if places >= 8 {
                candidate::<8, u64>(text, needle, self.probes, next)
            } else {
                return (next..places).find(|place| self.occurs_at(*place));
            }?;
            if self.occurs_at(place) {
                return Some(place);
            }
            if self.allowance < needle.len() {
                return self.find_from(place);
            }
            self.allowance -= needle.len();
            next = place + 1;
        }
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
