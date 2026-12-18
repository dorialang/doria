//! Whether a program's own code holds native-backed values.
//!
//! PHP output loads the shared native runtime only for a program whose code
//! can hold storage the runtime owns. Every declaration of a compiler-owned
//! source is reachable (Decision 0148 section 17), so the classes MIR holds
//! cannot answer this: a program that names a stream interface holds the
//! file classes too. Checking can: it records the type of every expression,
//! signature, property and enum payload the program's own code writes.

use std::collections::HashSet;

use crate::hir;
use crate::semantics::CallableTarget;
use crate::source::SourceId;
use crate::types::ResolvedType;

/// Whether code outside the compiler-owned stream and concurrency
/// declarations holds a value whose storage the native runtime owns (a file,
/// readiness set, transfer, cancellation state, pending request, or an
/// inline value that needs cleanup), or reads the monotonic clock for a
/// deadline.
pub(super) fn holds_native_storage(program: &hir::Program) -> bool {
    let runtime_classes = program
        .items
        .iter()
        .filter_map(|item| match item {
            hir::Item::Class(class)
                if runtime_declaration(class.span.source)
                    && (crate::mir::RuntimeClassPayload::for_declaration(
                        &class.name,
                        class.span.source,
                    )
                    .is_some()
                        || crate::compiler_known_stream::is_pending_request(&class.name)
                        || crate::inline_value::InlineValueKind::for_name(&class.name)
                            .is_some_and(|kind| kind.requires_owned_cleanup())) =>
            {
                Some(class.name.as_str())
            }
            _ => None,
        })
        .collect::<HashSet<_>>();
    let checked = &program.semantic_info;
    checked.call_targets.values().any(|target| {
        matches!(target, CallableTarget::Method { class_type, method_name, .. }
            if class_type.name == crate::compiler_known_time::DEADLINE && method_name == "fromNow")
    }) || checked
        .expression_types
        .iter()
        .any(|(span, ty)| !runtime_declaration(span.source) && holds(ty, &runtime_classes))
        || checked.callable_signatures.iter().any(|(span, signature)| {
            !runtime_declaration(span.source)
                && signature
                    .parameters
                    .iter()
                    .map(|parameter| &parameter.r#type)
                    .chain(std::iter::once(&signature.return_type))
                    .any(|ty| holds(ty, &runtime_classes))
        })
        || checked.property_families.values().any(|property| {
            !runtime_declaration(property.root_declaration.source)
                && holds(&property.ty, &runtime_classes)
        })
        || checked.enums.iter().any(|definition| {
            !runtime_declaration(definition.declaration.source)
                && definition
                    .cases
                    .iter()
                    .flat_map(|case| &case.payload)
                    .any(|payload| holds(&payload.ty, &runtime_classes))
        })
}

fn runtime_declaration(source: SourceId) -> bool {
    source == crate::compiler_known_stream::SOURCE_ID
        || source == crate::compiler_known_concurrency::SOURCE_ID
}

fn holds(ty: &ResolvedType, runtime_classes: &HashSet<&str>) -> bool {
    match ty {
        ResolvedType::Class(class) => runtime_classes.contains(class.name.as_str()),
        ResolvedType::Nullable(inner)
        | ResolvedType::TypedArray(inner)
        | ResolvedType::List(inner)
        | ResolvedType::Set(inner)
        | ResolvedType::SortedSet(inner)
        | ResolvedType::PriorityQueue(inner)
        | ResolvedType::Deque(inner)
        | ResolvedType::SharedHandle(_, inner) => holds(inner, runtime_classes),
        ResolvedType::Dictionary(key, value) | ResolvedType::SortedDictionary(key, value) => {
            holds(key, runtime_classes) || holds(value, runtime_classes)
        }
        ResolvedType::Function(function) => {
            holds(&function.return_type, runtime_classes)
                || function
                    .parameters
                    .iter()
                    .any(|parameter| holds(&parameter.ty, runtime_classes))
        }
        _ => false,
    }
}
