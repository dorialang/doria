//! The valid Doria programs PHP output refuses, because PHP cannot keep
//! their behavior. Each refusal names the construct, points at its source
//! and sends the reader to the `native` or `debug` target.

use super::{Emit, Gap};
use crate::diagnostics::Diagnostic;
use crate::mir;
use crate::source::Span;

/// Unicode text operations PHP keeps exactly only with optional extensions.
const STRING_RUNTIME: &str = "B2501";
/// Collection and ownership shapes PHP's arrays and references cannot keep.
const COLLECTION: &str = "B2301";
/// Class constants PHP reserves the name of.
const CONSTANT: &str = "B2001";
/// Collections keyed by enum values that PHP output does not keep.
const ENUM_CORE: &str = "B4601";
const ENUM_CORE_TITLE: &str = "PHP Target Cannot Order Or Hash Enum Values Yet";

fn refuse<T>(code: &'static str, feature: String, extensions: bool, span: Span) -> Emit<T> {
    Err(Gap::Unsupported(vec![Diagnostic::new(
        code,
        format!(
            "PHP compatibility backend cannot preserve {feature} exactly{}; use the `native` or `debug` target for this valid Doria program",
            if extensions { " without optional extensions" } else { "" }
        ),
        span,
    )]))
}

/// A `String` operation other than hashing and `String::fromBytes`.
pub(super) fn string_operation<T>(call: &mir::StringIntrinsicCall) -> Emit<T> {
    use mir::StringIntrinsicKind as Kind;
    let feature = match call.kind {
        Kind::GraphemeBoundaryAfter | Kind::TextBetween => {
            "String intrinsic property `graphemes`".to_string()
        }
        kind if kind.is_property() => {
            format!("String intrinsic property `{}`", kind.source_name())
        }
        kind => format!("Unicode String operation `String::{}`", kind.source_name()),
    };
    refuse(STRING_RUNTIME, feature, true, call.span)
}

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

/// A typed array region (Decision 0148 section 8). PHP output builds byte
/// regions only.
pub(super) fn array_region<T>(span: Span) -> Emit<T> {
    refuse(
        COLLECTION,
        "typed array regions (`ArrayRegion<T>` and `WritableArrayRegion<T>`)".into(),
        false,
        span,
    )
}

/// A collection whose keys are values of `enumeration`.
pub(super) fn enum_keyed_collection<T>(collection: &str, enumeration: &str, span: Span) -> Emit<T> {
    Err(Gap::Unsupported(vec![
        Diagnostic::new(
            ENUM_CORE,
            format!(
                "PHP compatibility backend does not generate a `{collection}` keyed by the enum `{enumeration}` yet; use the `native` or `debug` target for this valid Doria program"
            ),
            span,
        )
        .with_title(ENUM_CORE_TITLE),
    ]))
}

/// Refuses a program PHP cannot keep the behavior of as a whole: a class
/// constant named `class`, or code that keeps a `Set` or `Dictionary` keyed
/// by enum values in a PHP array, whose keys take no enum objects, or a
/// `SortedDictionary` keyed by enum values. `SortedSet` and `PriorityQueue`
/// order enum values through the enum's `compare`.
pub(super) fn check(context: &super::Context<'_>) -> Emit<()> {
    use mir::{CollectionKind, ScalarType, Type};
    let program = context.program;
    // PHP reads `Name::class` as the class's name, so no class constant
    // may be called `class`, in any letter case.
    if let Some(constant) = program
        .constants
        .iter()
        .find(|constant| constant.class.is_some() && constant.name.eq_ignore_ascii_case("class"))
    {
        return refuse(
            CONSTANT,
            format!(
                "class constant `{}` because PHP reserves `class` for class-name fetching",
                constant.name
            ),
            false,
            constant.source_span,
        );
    }
    for function in &program.functions {
        if context.skipped.contains(&function.id) && function.closure.is_none() {
            continue;
        }
        for local in &function.locals {
            let (Type::Collection(id) | Type::NullableCollection(id)) = local.ty else {
                continue;
            };
            let collection = context.collection_type(id)?;
            let name = match collection.kind {
                CollectionKind::Set if !collection.uses_core_operations() => "Set",
                CollectionKind::Dictionary if !collection.uses_core_operations() => "Dictionary",
                CollectionKind::SortedDictionary => "SortedDictionary",
                _ => continue,
            };
            let enumeration = match collection.key.unwrap_or(collection.value) {
                Type::Scalar(ScalarType::Enum(id)) => id,
                Type::PayloadEnum(ty) => ty.id,
                _ => continue,
            };
            let enumeration = program
                .enums
                .iter()
                .find(|definition| definition.id == enumeration)
                .map_or("<enum>", |definition| definition.name.as_str());
            // The first expression of the function that has such a value.
            let span = program
                .enum_keyed_collections
                .iter()
                .copied()
                .find(|site| function.source_span.contains(*site))
                .unwrap_or(function.source_span);
            return enum_keyed_collection(name, enumeration, span);
        }
    }
    Ok(())
}
