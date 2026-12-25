#[derive(
    serde::Serialize,
    serde::Deserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
)]
pub struct SourceId(pub u32);

impl SourceId {
    /// Whether this identity belongs to a source embedded in the compiler
    /// ([`crate::compiler_known::sources`]). Authored sources never receive
    /// these identities, and no editor or report can open them.
    pub fn is_compiler_owned(self) -> bool {
        crate::compiler_known::source(self).is_some()
    }
}

/// A compiler-owned expansion of authored syntax. Zero denotes source syntax.
/// Locations remain real byte ranges; this identity separates semantic facts.
#[derive(
    serde::Serialize,
    serde::Deserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
)]
pub struct ExpansionId(pub u32);

#[derive(
    serde::Serialize,
    serde::Deserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
)]
pub struct Span {
    pub source: SourceId,
    pub start: usize,
    pub end: usize,
    pub expansion: ExpansionId,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct NameSegmentRef {
    pub text: String,
    pub span: Span,
}

/// A source-preserving Doria name. Separators are retained independently so
/// diagnostics and editor tooling never need to reconstruct authored syntax
/// from a flattened semantic name.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct QualifiedNameRef {
    pub segments: Vec<NameSegmentRef>,
    pub separator_spans: Vec<Span>,
    pub span: Span,
}

impl QualifiedNameRef {
    pub fn unqualified(text: impl Into<String>, span: Span) -> Self {
        Self {
            segments: vec![NameSegmentRef {
                text: text.into(),
                span,
            }],
            separator_spans: Vec::new(),
            span,
        }
    }

    pub fn canonical(&self) -> String {
        self.segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join("\\")
    }

    pub fn is_qualified(&self) -> bool {
        !self.separator_spans.is_empty()
    }

    pub fn final_segment(&self) -> &NameSegmentRef {
        self.segments
            .last()
            .expect("a parsed qualified name has at least one segment")
    }
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self::in_source(SourceId::default(), start, end)
    }

    pub fn in_source(source: SourceId, start: usize, end: usize) -> Self {
        Self {
            source,
            start,
            end,
            expansion: ExpansionId::default(),
        }
    }

    pub fn at(self, start: usize, end: usize) -> Self {
        Self { start, end, ..self }
    }

    /// Use only for source presentation/navigation, never semantic lookup.
    pub const fn authored(self) -> Self {
        Self {
            expansion: ExpansionId(0),
            ..self
        }
    }

    pub const fn in_expansion(self, expansion: ExpansionId) -> Self {
        Self { expansion, ..self }
    }

    pub fn contains(self, other: Span) -> bool {
        self.source == other.source
            && self.expansion == other.expansion
            && self.start <= other.start
            && other.end <= self.end
    }

    pub fn merge(self, other: Span) -> Span {
        debug_assert_eq!(self.source, other.source);
        debug_assert_eq!(self.expansion, other.expansion);
        Span {
            source: self.source,
            start: self.start.min(other.start),
            end: self.end.max(other.end),
            expansion: self.expansion,
        }
    }
}

/// Facts keyed by source position, for finding the ones a declaration covers
/// or the declaration that covers one without visiting the whole program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpanIndex<T> {
    entries: Vec<(Span, T)>,
    /// The next larger entry around each one, for entries that nest or lie
    /// apart.
    outer: Vec<Option<usize>>,
}

impl<T> Default for SpanIndex<T> {
    fn default() -> Self {
        Self::new([])
    }
}

impl<T> SpanIndex<T> {
    pub(crate) fn new(entries: impl IntoIterator<Item = (Span, T)>) -> Self {
        let mut entries = entries.into_iter().collect::<Vec<_>>();
        entries.sort_by_key(|(span, _)| Self::position(*span));
        let mut outer = vec![None; entries.len()];
        let mut previous = None;
        // Of the entries that start at one place, the larger ones are around
        // the smaller.
        for group in entries.chunk_by(|left, right| Self::start(left.0) == Self::start(right.0)) {
            let first = previous.map_or(0, |(first, length)| first + length);
            let mut around = previous.map(|(first, _)| first);
            for position in (first..first + group.len()).rev() {
                while around.is_some_and(|candidate: usize| {
                    !entries[candidate].0.contains(entries[position].0)
                }) {
                    around = around.and_then(|candidate| outer[candidate]);
                }
                outer[position] = around;
                around = Some(position);
            }
            previous = Some((first, group.len()));
        }
        Self { entries, outer }
    }

    fn start(span: Span) -> (SourceId, ExpansionId, usize) {
        (span.source, span.expansion, span.start)
    }

    fn position(span: Span) -> (SourceId, ExpansionId, usize, usize) {
        (span.source, span.expansion, span.start, span.end)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &(Span, T)> {
        self.entries.iter()
    }

    /// The entries `outer` contains, in source order.
    pub(crate) fn within(&self, outer: Span) -> impl Iterator<Item = &(Span, T)> {
        let first = self.entries.partition_point(|(span, _)| {
            Self::position(*span) < (outer.source, outer.expansion, outer.start, 0)
        });
        self.entries[first..]
            .iter()
            .take_while(move |(span, _)| {
                (span.source, span.expansion) == (outer.source, outer.expansion)
                    && span.start <= outer.end
            })
            .filter(move |(span, _)| outer.contains(*span))
    }

    /// The entries that contain `inner`, the innermost first, for entries that
    /// nest or lie apart.
    pub(crate) fn around(&self, inner: Span) -> impl Iterator<Item = &(Span, T)> {
        let next = self
            .entries
            .partition_point(|(span, _)| Self::start(*span) <= Self::start(inner));
        let nearest = self.entries[..next].last().map(|(span, _)| {
            self.entries[..next]
                .partition_point(|(other, _)| Self::start(*other) < Self::start(*span))
        });
        std::iter::successors(nearest, |position| self.outer[*position])
            .map(|position| &self.entries[position])
            .filter(move |(span, _)| span.contains(inner))
    }

    /// The innermost entry that contains `inner`.
    pub(crate) fn enclosing(&self, inner: Span) -> Option<&T> {
        self.around(inner).next().map(|(_, value)| value)
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub id: SourceId,
    pub path: String,
    pub text: String,
    line_starts: Vec<usize>,
}

impl SourceFile {
    pub fn new(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::with_id(SourceId::default(), path, text)
    }

    pub fn with_id(id: SourceId, path: impl Into<String>, text: impl Into<String>) -> Self {
        let text = text.into();
        let mut line_starts = vec![0];
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(index + 1);
            }
        }

        Self {
            id,
            path: path.into(),
            text,
            line_starts,
        }
    }

    pub fn line_col(&self, byte_index: usize) -> (usize, usize) {
        let line_index = match self.line_starts.binary_search(&byte_index) {
            Ok(index) => index,
            Err(index) => index.saturating_sub(1),
        };
        let line_start = self.line_starts[line_index];
        (line_index + 1, byte_index.saturating_sub(line_start) + 1)
    }

    pub fn line_text(&self, line: usize) -> &str {
        if line == 0 || line > self.line_starts.len() {
            return "";
        }

        let start = self.line_starts[line - 1];
        let end = self
            .line_starts
            .get(line)
            .copied()
            .unwrap_or(self.text.len());
        self.text[start..end].trim_end_matches(['\n', '\r'])
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.line_starts
            .get(line.saturating_sub(1))
            .copied()
            .unwrap_or(self.text.len())
    }
}

#[cfg(test)]
mod span_index_tests {
    use super::*;

    fn span(source: u32, expansion: u32, start: usize, end: usize) -> Span {
        Span {
            source: SourceId(source),
            start,
            end,
            expansion: ExpansionId(expansion),
        }
    }

    #[test]
    fn finds_what_a_visit_to_every_position_finds() {
        let mut spans = Vec::new();
        for source in 0..2 {
            for expansion in 0..2 {
                for start in 0..7 {
                    spans.extend((start..7).map(|end| span(source, expansion, start, end)));
                }
            }
        }
        let index = SpanIndex::new(spans.iter().rev().map(|span| (*span, *span)));
        let effects = spans
            .iter()
            .map(|span| (*span, Vec::new()))
            .collect::<crate::checked_effects::EffectSiteMap>();
        for outer in &spans {
            let mut expected = spans.clone();
            expected.retain(|span| outer.contains(*span));
            let found = index.within(*outer).map(|(span, _)| *span);
            assert_eq!(found.collect::<Vec<_>>(), expected);
            let found = crate::checked_effects::effect_sites_within(&effects, *outer);
            let mut found = found.map(|(span, _)| *span).collect::<Vec<_>>();
            found.sort();
            expected.sort();
            assert_eq!(found, expected);
        }
    }

    #[test]
    fn finds_the_declaration_around_a_position() {
        let declarations = [(0, 10), (10, 20), (25, 30)].map(|(start, end)| span(0, 0, start, end));
        let index = SpanIndex::new(declarations.map(|span| (span, span)));
        assert_eq!(index.enclosing(span(0, 0, 3, 8)), Some(&declarations[0]));
        assert_eq!(index.enclosing(span(0, 0, 10, 20)), Some(&declarations[1]));
        assert_eq!(index.enclosing(span(0, 0, 22, 24)), None);
        assert_eq!(index.enclosing(span(0, 0, 18, 26)), None);
        assert_eq!(index.enclosing(span(1, 0, 3, 8)), None);
    }

    #[test]
    fn finds_the_innermost_declaration_as_a_full_comparison_does() {
        let nested = [
            (0, 40),
            (2, 20),
            (2, 10),
            (4, 8),
            (12, 20),
            (25, 25),
            (50, 60),
            (50, 55),
        ];
        let declarations = [(0, 0), (0, 1), (1, 0)]
            .into_iter()
            .flat_map(|(source, expansion)| {
                nested.map(|(start, end)| span(source, expansion, start, end))
            })
            .collect::<Vec<_>>();
        let index = SpanIndex::new(declarations.iter().rev().map(|span| (*span, *span)));
        for (source, expansion) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
            for start in 0..=61 {
                for end in start..=61 {
                    let inner = span(source, expansion, start, end);
                    let expected = declarations
                        .iter()
                        .filter(|outer| outer.contains(inner))
                        .min_by_key(|outer| outer.end - outer.start);
                    assert_eq!(index.enclosing(inner), expected, "{inner:?}");
                    let around = declarations.iter().filter(|outer| outer.contains(inner));
                    assert_eq!(index.around(inner).count(), around.count(), "{inner:?}");
                }
            }
        }
    }
}
