//! Whether a program's own code holds native-backed values or operates a
//! standard device.
//!
//! PHP output loads the shared native runtime only for a program whose code
//! can hold storage the runtime owns or transfer through a standard device.
//! Every declaration of a compiler-owned source is reachable (Decision 0148
//! section 17), so the classes and methods MIR holds cannot answer this: a
//! program that names a stream interface holds the file classes and the
//! standard devices' transfer methods too. Checking can: it records the type
//! of every expression, signature, property and enum payload the program's
//! own code writes, and the target of every call it makes.

use crate::collections::HashSet;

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
    // A program holds only values of classes it declares or uses.
    let uses_deadlines =
        declares_class(program, |name| name == crate::compiler_known_time::DEADLINE);
    if uses_deadlines
        && checked.call_targets.values().any(|target| {
            matches!(target, CallableTarget::Method { class_type, method_name, .. }
                if class_type.name == crate::compiler_known_time::DEADLINE
                    && method_name == "fromNow")
        })
    {
        return true;
    }
    if runtime_classes.is_empty() {
        return false;
    }
    checked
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

/// Whether code outside the compiler-owned sources operates a standard
/// device: it calls a member of `StandardInput`, `StandardOutput` or
/// `StandardError`, or one a generic call can select; it hands a device to
/// generic code as a type argument (a `LineReader<StandardInput>` reads
/// through it); or it converts a device to an interface or mixed value and
/// dispatches a stream read, write or pending transfer through an
/// interface. A standard device transfers through the shared runtime, so
/// its use selects the runtime's standard I/O for the whole program before
/// any input is read.
pub(super) fn operates_standard_device(program: &hir::Program) -> bool {
    use crate::compiler_known_stream::{standard_device, StreamOperation};
    if !declares_class(program, |name| standard_device(name).is_some()) {
        return false;
    }
    let checked = &program.semantic_info;
    let own = |span: crate::source::Span| !span.source.is_compiler_owned();
    let mut erased = false;
    let mut dispatches = false;
    let targets = checked.call_targets.iter().chain(
        checked
            .property_accessor_calls
            .iter()
            .filter_map(|(span, calls)| Some((span, &calls.getter.as_ref()?.target))),
    );
    for (_, target) in targets.filter(|(span, _)| own(**span)) {
        match target {
            CallableTarget::Method { class_type, .. }
                if standard_device(&class_type.name).is_some() =>
            {
                return true;
            }
            CallableTarget::InterfaceMethod { requirement, .. } => {
                dispatches |= StreamOperation::from_requirement(*requirement)
                    .is_some_and(|operation| operation != StreamOperation::ReadinessSource);
            }
            CallableTarget::ConstrainedMethod {
                requirement,
                implementations,
                ..
            } => {
                if implementations.iter().any(|implementation| {
                    standard_device(&implementation.declaring_class.name).is_some()
                }) {
                    return true;
                }
                dispatches |= StreamOperation::from_requirement(*requirement)
                    .is_some_and(|operation| operation != StreamOperation::ReadinessSource);
            }
            _ => {}
        }
    }
    let device = |ty: &ResolvedType| matches!(ty, ResolvedType::Class(class) if standard_device(&class.name).is_some());
    let mut generic_arguments = checked
        .generic_call_specializations
        .iter()
        .filter(|(span, _)| own(**span))
        .flat_map(|(_, specialization)| &specialization.arguments)
        .map(|crate::semantics::GenericArgument::Type(ty)| ty);
    if generic_arguments.any(|ty| mentions(ty, &device)) {
        return true;
    }
    for (span, ty) in checked
        .expression_types
        .iter()
        .filter(|(span, _)| own(**span))
    {
        if let ResolvedType::Class(class) = ty {
            if class
                .arguments
                .iter()
                .any(|argument| mentions(argument, &device))
            {
                return true;
            }
        }
        let ty = match ty {
            ResolvedType::Nullable(inner) => inner.as_ref(),
            ty => ty,
        };
        erased |= device(ty)
            && (checked.interface_conversion_types.contains_key(span)
                || checked.mixed_box_plans.contains_key(span));
    }
    erased && dispatches
}

/// Whether the program has a class with such a name. Name resolution adds the
/// compiler-known classes that a program uses to its declarations.
fn declares_class(program: &hir::Program, named: impl Fn(&str) -> bool) -> bool {
    program
        .items
        .iter()
        .any(|item| matches!(item, hir::Item::Class(class) if named(&class.name)))
}

/// Whether the type is, or names among its arguments, a type `matches`
/// accepts.
fn mentions(ty: &ResolvedType, matches: &impl Fn(&ResolvedType) -> bool) -> bool {
    matches(ty)
        || match ty {
            ResolvedType::Class(class) => class
                .arguments
                .iter()
                .any(|argument| mentions(argument, matches)),
            ResolvedType::Nullable(inner) => mentions(inner, matches),
            _ => false,
        }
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
