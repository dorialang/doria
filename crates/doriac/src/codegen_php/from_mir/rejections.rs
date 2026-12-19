//! The valid Doria programs PHP output does not build yet: C values
//! outside unsafe code, which PHP output takes only through the native
//! companion library (E0784, Decision 0148). Each refusal names the
//! construct and points at its source.

use super::{Emit, Gap};
use crate::diagnostics::Diagnostic;
use crate::mir;
use crate::source::Span;

/// The C values the program's own code holds outside unsafe code. PHP
/// output takes the C data model only through the native companion
/// library, which runs unsafe code. Each site is reported once, in source
/// order, as the checker reports its findings; a site inside another
/// reported site is part of that one.
pub(super) fn foreign_values(program: &mir::Program) -> Emit<()> {
    let mut sites = program.foreign_values.clone();
    sites.sort_by_key(|site| (site.span.start, std::cmp::Reverse(site.span.end)));
    let mut reported: Vec<&mir::ForeignValueSite> = Vec::new();
    for site in &sites {
        let inside = reported.iter().any(|outer| {
            outer.span.source == site.span.source
                && outer.span.start <= site.span.start
                && site.span.end <= outer.span.end
        });
        if !inside {
            reported.push(site);
        }
    }
    if reported.is_empty() {
        return Ok(());
    }
    Err(Gap::Unsupported(
        reported
            .into_iter()
            .map(|site| foreign_value(site.kind, site.span))
            .collect(),
    ))
}

/// The E0784 diagnostic for a C value of `kind` at `span`.
fn foreign_value(kind: mir::ForeignValueKind, span: Span) -> Diagnostic {
    use mir::ForeignValueKind as Kind;
    let (title, values) = match kind {
        Kind::BoundaryValue => (
            "C Boundary Values Cannot Be Built For PHP Output Yet",
            "C boundary values",
        ),
        Kind::Pointer => ("Pointers Cannot Be Built For PHP Output Yet", "pointers"),
        Kind::ForeignString => (
            "Foreign Strings Cannot Be Built For PHP Output Yet",
            "`CString` and `Utf16String` values",
        ),
        Kind::Aggregate => (
            "Foreign Values Cannot Be Built For PHP Output Yet",
            "foreign structs and unions",
        ),
        Kind::Layout => (
            "Foreign Layouts Cannot Be Built For PHP Output Yet",
            "the size and alignment of foreign structs and unions",
        ),
    };
    crate::unsafe_code::companion_form(
        span,
        title,
        format!("{values} are part of Doria; PHP output does not build them yet"),
    )
}

/// A C value a construct outside unsafe code holds where no source
/// expression of it is checked, such as a compiler-owned declaration: the
/// same refusal, at the function that holds it.
pub(super) fn foreign_code<T>(span: Span) -> Emit<T> {
    Err(Gap::Unsupported(vec![crate::unsafe_code::companion_form(
        span,
        "Foreign Values Cannot Be Built For PHP Output Yet",
        "C values are part of Doria; PHP output does not build them outside unsafe code yet",
    )]))
}

/// A pointer operation of a host operation in unsafe code whose value PHP
/// output does not build yet: the refusal names it at `span`.
pub(super) fn host_pointer<T>(span: Span, title: &str, values: &str) -> Emit<T> {
    Err(Gap::Unsupported(vec![crate::unsafe_code::companion_form(
        span,
        title,
        format!("{values} are part of Doria; PHP output does not build them yet"),
    )]))
}
