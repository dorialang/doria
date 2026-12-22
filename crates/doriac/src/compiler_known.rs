//! The registry of compiler-known Doria modules.
//!
//! [`MODULES`] lists every module the compiler can add to a program, once, in
//! augmentation order. Each entry owns the module's source identity and text,
//! whether lowered programs list that source, the canonical types authored
//! code can name, the authored-source reader that decides whether a program
//! needs it, and the step that adds its declarations. Every compilation path
//! (standalone sources, compilation graphs and editor analysis) reads these
//! facts from here, so a new module is registered in one place.

use crate::ast::Program;
use crate::collections::HashMap;
use crate::diagnostics::{Diagnostic, DiagnosticResult};
use crate::names::{
    CompilationContext, CompilerKnownProvenance, CompilerSymbolIdentity, Edition,
    GlobalSymbolFacts, PackageIdentity, SourceIdentity,
};
use crate::source::{SourceFile, SourceId, Span};

/// A compiler-known module. Its declarations are ordinary Doria (or, for the
/// synthetic I/O source, ordinary AST) that joins a program only when the
/// program needs it.
pub(crate) struct CompilerKnownModule {
    /// The source the module's declarations come from. The assertion surface
    /// has none of its own: its declarations carry the synthetic I/O source.
    pub(crate) source: Option<CompilerKnownSource>,
    /// The types authored source can name, and the identity they resolve to.
    pub(crate) canonical_types: Option<CanonicalTypes>,
    /// Reads authored text, before name resolution, for uses no resolved
    /// name shows, such as I/O intrinsics or `->graphemes`.
    pub(crate) reads_authored: Option<fn(&SourceFile) -> DiagnosticResult<bool>>,
    /// Adds the module's declarations to a resolved program. Contracts have
    /// none: checking and lowering read their declarations directly.
    pub(crate) augmentation: Option<Augmentation>,
}

/// A source embedded in the compiler. Authored sources never receive these
/// identities, and no editor or report can open them.
pub struct CompilerKnownSource {
    pub id: SourceId,
    /// The source identity and display path.
    pub name: &'static str,
    pub text: SourceText,
    /// Whether a lowered program lists this source among its source units
    /// when it declares anything from it. Unlisted sources are validated
    /// against this registry instead.
    pub listed_in_lowered_programs: bool,
}

pub enum SourceText {
    /// Declarations built directly as AST. Their spans identify declarations
    /// and are not offsets into any text.
    Synthetic,
    /// Doria source text the compiler parses.
    Doria(fn() -> &'static str),
}

pub(crate) struct CanonicalTypes {
    pub(crate) names: fn() -> &'static [&'static str],
    pub(crate) identity: fn(String) -> CompilerSymbolIdentity,
    pub(crate) provenance: CompilerKnownProvenance,
}

pub(crate) struct Augmentation {
    /// Whether the program as resolved needs the module.
    needed: fn(&AugmentationQuery<'_>) -> bool,
    /// Whether declarations other modules added need this module, decided
    /// after every module has had its turn. A compiler-known module can bring
    /// interface slots that no authored name shows, such as the
    /// `Iterable<string>` behind `$text->graphemes`.
    needed_by_other_modules: Option<fn(&Program) -> bool>,
    augment: fn(&Program, &GlobalSymbolFacts) -> Program,
}

struct AugmentationQuery<'a> {
    program: &'a Program,
    facts: &'a GlobalSymbolFacts,
    /// Whether this module's authored-source reader found a use.
    authored: bool,
}

const MODULE_COUNT: usize = 9;

pub(crate) static MODULES: [CompilerKnownModule; MODULE_COUNT] = [
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_io::SYNTHETIC_SOURCE_ID,
            name: crate::compiler_known_io::SYNTHETIC_SOURCE_IDENTITY,
            text: SourceText::Synthetic,
            listed_in_lowered_programs: false,
        }),
        canonical_types: Some(CanonicalTypes {
            names: || &crate::compiler_known_io::CANONICAL_TYPES,
            identity: CompilerSymbolIdentity::StandardIo,
            provenance: CompilerKnownProvenance::StandardIo,
        }),
        reads_authored: Some(crate::compiler_known_io::source_uses_io_intrinsics),
        augmentation: Some(Augmentation {
            needed: |query| {
                query.authored
                    || crate::compiler_known_io::resolved_program_uses_canonical_io(
                        query.facts,
                        query.program,
                    )
            },
            needed_by_other_modules: Some(crate::compiler_known_io::program_uses_interface_slots),
            augment: |program, _| crate::compiler_known_io::augment_program(program),
        }),
    },
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_contracts::SOURCE_ID,
            name: crate::compiler_known_contracts::SOURCE_NAME,
            text: SourceText::Doria(|| crate::compiler_known_contracts::SOURCE_TEXT),
            listed_in_lowered_programs: false,
        }),
        canonical_types: None,
        reads_authored: None,
        augmentation: None,
    },
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_stream::SOURCE_ID,
            name: crate::compiler_known_stream::SOURCE_NAME,
            text: SourceText::Doria(|| crate::compiler_known_stream::SOURCE_TEXT),
            listed_in_lowered_programs: true,
        }),
        canonical_types: Some(CanonicalTypes {
            names: || &crate::compiler_known_stream::CANONICAL_TYPES,
            identity: CompilerSymbolIdentity::StandardIo,
            provenance: CompilerKnownProvenance::StandardIo,
        }),
        reads_authored: None,
        augmentation: Some(Augmentation {
            needed: |query| crate::compiler_known_stream::resolved_facts_use_streams(query.facts),
            needed_by_other_modules: None,
            augment: crate::compiler_known_stream::augment_program_for,
        }),
    },
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_time::SOURCE_ID,
            name: crate::compiler_known_time::SOURCE_NAME,
            text: SourceText::Doria(|| crate::compiler_known_time::SOURCE_TEXT),
            listed_in_lowered_programs: true,
        }),
        canonical_types: Some(CanonicalTypes {
            names: || &crate::compiler_known_time::CANONICAL_TYPES,
            identity: CompilerSymbolIdentity::StandardTime,
            provenance: CompilerKnownProvenance::StandardTime,
        }),
        reads_authored: None,
        augmentation: Some(Augmentation {
            needed: |query| crate::compiler_known_time::resolved_facts_use_time(query.facts),
            needed_by_other_modules: None,
            augment: |program, _| crate::compiler_known_time::augment_program(program),
        }),
    },
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_concurrency::SOURCE_ID,
            name: crate::compiler_known_concurrency::SOURCE_NAME,
            text: SourceText::Doria(|| crate::compiler_known_concurrency::SOURCE_TEXT),
            listed_in_lowered_programs: true,
        }),
        canonical_types: Some(CanonicalTypes {
            names: || &crate::compiler_known_concurrency::CANONICAL_TYPES,
            identity: CompilerSymbolIdentity::StandardConcurrency,
            provenance: CompilerKnownProvenance::StandardConcurrency,
        }),
        reads_authored: None,
        augmentation: Some(Augmentation {
            needed: |query| {
                crate::compiler_known_concurrency::resolved_facts_use_concurrency(query.facts)
            },
            needed_by_other_modules: None,
            augment: |program, _| crate::compiler_known_concurrency::augment_program(program),
        }),
    },
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_term::SOURCE_ID,
            name: crate::compiler_known_term::SOURCE_NAME,
            text: SourceText::Doria(|| crate::compiler_known_term::SOURCE_TEXT),
            listed_in_lowered_programs: true,
        }),
        canonical_types: Some(CanonicalTypes {
            names: || &crate::compiler_known_term::CANONICAL_TYPES,
            identity: CompilerSymbolIdentity::StandardTerm,
            provenance: CompilerKnownProvenance::StandardTerm,
        }),
        reads_authored: None,
        augmentation: Some(Augmentation {
            needed: |query| crate::compiler_known_term::resolved_facts_use_term(query.facts),
            needed_by_other_modules: None,
            augment: |program, _| crate::compiler_known_term::augment_program(program),
        }),
    },
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_ffi::SOURCE_ID,
            name: crate::compiler_known_ffi::SOURCE_NAME,
            text: SourceText::Doria(crate::compiler_known_ffi::source_text),
            listed_in_lowered_programs: true,
        }),
        canonical_types: Some(CanonicalTypes {
            names: crate::compiler_known_ffi::canonical_types,
            identity: CompilerSymbolIdentity::StandardFfi,
            provenance: CompilerKnownProvenance::StandardFfi,
        }),
        reads_authored: None,
        augmentation: Some(Augmentation {
            needed: |query| crate::compiler_known_ffi::resolved_facts_use_ffi(query.facts),
            needed_by_other_modules: None,
            augment: |program, _| crate::compiler_known_ffi::augment_program(program),
        }),
    },
    CompilerKnownModule {
        source: Some(CompilerKnownSource {
            id: crate::compiler_known_text::SOURCE_ID,
            name: crate::compiler_known_text::SOURCE_NAME,
            text: SourceText::Doria(|| crate::compiler_known_text::SOURCE_TEXT),
            listed_in_lowered_programs: true,
        }),
        // Compiler-private: only lowering of `->graphemes` reaches it
        // (Decision 0147).
        canonical_types: None,
        reads_authored: Some(|source| {
            Ok(crate::compiler_known_text::source_uses_graphemes(source))
        }),
        augmentation: Some(Augmentation {
            needed: |query| query.authored,
            needed_by_other_modules: None,
            augment: |program, _| crate::compiler_known_text::augment_program(program),
        }),
    },
    CompilerKnownModule {
        source: None,
        // Test declarations and assertions resolve through their own
        // identities, `compiler_known_test::symbol_id`.
        canonical_types: None,
        reads_authored: None,
        augmentation: Some(Augmentation {
            needed: |query| {
                crate::compiler_known_test::resolved_facts_use_assertion_surface(query.facts)
            },
            needed_by_other_modules: None,
            augment: |program, _| crate::compiler_known_test::augment_program(program),
        }),
    },
];

impl CompilerKnownSource {
    pub fn text(&self) -> &'static str {
        match self.text {
            SourceText::Synthetic => "",
            SourceText::Doria(text) => text(),
        }
    }

    /// Whether `span` is a valid location in this source.
    pub fn contains(&self, span: Span) -> bool {
        span.source == self.id
            && match self.text {
                SourceText::Synthetic => true,
                SourceText::Doria(text) => span.start <= span.end && span.end <= text().len(),
            }
    }

    fn compilation_context(&self, edition: Edition) -> CompilationContext {
        CompilationContext {
            edition,
            package: PackageIdentity::CompilerKnown,
            source: SourceIdentity(self.name.to_string()),
            unsafe_policy: crate::build_plan::UnsafePolicy::Allow,
        }
    }

    fn hir_unit(&self) -> crate::hir::SourceUnit {
        crate::hir::SourceUnit {
            id: self.id,
            identity: SourceIdentity(self.name.to_string()),
            package: PackageIdentity::CompilerKnown,
            display_path: self.name.to_string(),
            scope: crate::build_plan::SourceScope::Main,
            origin: crate::build_plan::SourceOrigin::Explicit,
            generated_for: None,
            active: true,
            source: SourceFile::with_id(self.id, self.name, self.text()),
        }
    }
}

/// Every compiler-known source, in registry order.
pub fn sources() -> impl Iterator<Item = &'static CompilerKnownSource> {
    MODULES.iter().filter_map(|module| module.source.as_ref())
}

pub fn source(id: SourceId) -> Option<&'static CompilerKnownSource> {
    sources().find(|source| source.id == id)
}

/// Every family of canonical types authored source can name.
pub(crate) fn canonical_types() -> impl Iterator<Item = &'static CanonicalTypes> {
    MODULES
        .iter()
        .filter_map(|module| module.canonical_types.as_ref())
}

/// Adds every compiler-known source to the texts and contexts semantic
/// analysis reads by span. Compiler-known sources take the edition of the
/// compilation they join.
pub(crate) fn add_semantic_sources(
    edition: Edition,
    source_texts: &mut HashMap<SourceId, &str>,
    contexts: &mut HashMap<SourceId, CompilationContext>,
) {
    for source in sources() {
        source_texts.insert(source.id, source.text());
        contexts.insert(source.id, source.compilation_context(edition));
    }
}

/// Lists each compiler-known source a lowered program declares something
/// from, with the compiler-known package that owns them.
pub(crate) fn append_hir_sources(program: &mut crate::hir::Program) {
    for source in sources().filter(|source| source.listed_in_lowered_programs) {
        let declared = program.items.iter().any(|item| match item {
            crate::hir::Item::Class(class) => class.span.source == source.id,
            crate::hir::Item::Enum(declaration) => declaration.span.source == source.id,
            _ => false,
        });
        if !declared {
            continue;
        }
        program.sources.push(source.hir_unit());
        if !program
            .packages
            .iter()
            .any(|package| package.identity == PackageIdentity::CompilerKnown)
        {
            program.packages.push(crate::hir::PackageUnit {
                identity: PackageIdentity::CompilerKnown,
                normal_dependencies: Vec::new(),
                development_dependencies: Vec::new(),
            });
        }
    }
}

/// The modules whose authored-source readers found a use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AuthoredUses(u32);

impl AuthoredUses {
    /// Reads one authored source, stopping at the first reader that fails.
    pub(crate) fn read(source: &SourceFile) -> DiagnosticResult<Self> {
        let mut uses = Self::default();
        for (index, reader) in Self::readers() {
            if reader(source)? {
                uses.insert(index);
            }
        }
        Ok(uses)
    }

    /// Reads one source of a compilation graph. A reader that fails adds its
    /// diagnostics and leaves its module unmarked; the other readers still run.
    pub(crate) fn read_reporting(source: &SourceFile, diagnostics: &mut Vec<Diagnostic>) -> Self {
        let mut uses = Self::default();
        for (index, reader) in Self::readers() {
            match reader(source) {
                Ok(true) => uses.insert(index),
                Ok(false) => {}
                Err(found) => diagnostics.extend(found),
            }
        }
        uses
    }

    fn readers() -> impl Iterator<Item = (usize, fn(&SourceFile) -> DiagnosticResult<bool>)> {
        MODULES
            .iter()
            .enumerate()
            .filter_map(|(index, module)| module.reads_authored.map(|reader| (index, reader)))
    }

    fn insert(&mut self, index: usize) {
        self.0 |= 1 << index;
    }

    fn contains(self, index: usize) -> bool {
        self.0 & (1 << index) != 0
    }
}

impl std::ops::BitOrAssign for AuthoredUses {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Adds the compiler-known declarations a resolved program needs, in
/// registry order, for every compilation path. `authored` reports what the
/// authored text uses that no resolved name shows.
///
/// After every module has had its turn, a module that was not added is
/// decided once more over the program as the compiler will check it, since
/// declarations other modules added can need it.
pub(crate) fn augment(
    program: &Program,
    facts: &GlobalSymbolFacts,
    authored: AuthoredUses,
) -> Program {
    let mut program = program.clone();
    let mut added = [false; MODULE_COUNT];
    for (index, module) in MODULES.iter().enumerate() {
        let Some(augmentation) = &module.augmentation else {
            continue;
        };
        let query = AugmentationQuery {
            program: &program,
            facts,
            authored: authored.contains(index),
        };
        if (augmentation.needed)(&query) {
            program = (augmentation.augment)(&program, facts);
            added[index] = true;
        }
    }
    for (index, module) in MODULES.iter().enumerate() {
        let Some(augmentation) = &module.augmentation else {
            continue;
        };
        if !added[index]
            && augmentation
                .needed_by_other_modules
                .is_some_and(|needed| needed(&program))
        {
            program = (augmentation.augment)(&program, facts);
        }
    }
    program
}
