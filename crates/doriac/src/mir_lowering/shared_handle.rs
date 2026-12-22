//! Lowers every expression whose value is a shared-ownership handle: strong and
//! weak references of both families and the access objects of the writable one,
//! nullable or not.
//!
//! The handle's MIR type selects its representation, and the general value
//! builders produce it. A source form, such as a collection member or a call,
//! is therefore either available to every handle type or to none.

use super::*;
use crate::types::SharedHandleKind;

/// The handle kind and payload of `ty`, and whether `ty` is nullable.
fn handle(ty: mir::Type) -> Option<(SharedHandleKind, mir::SharedPayload, bool)> {
    let (present, nullable) = non_null_match_type(ty);
    let (kind, payload) = match present {
        mir::Type::SharedReference(payload) => (SharedHandleKind::SharedReference, payload),
        mir::Type::WeakReference(payload) => (SharedHandleKind::WeakReference, payload),
        mir::Type::WritableSharedReference(payload) => {
            (SharedHandleKind::WritableSharedReference, payload)
        }
        mir::Type::WritableWeakReference(payload) => {
            (SharedHandleKind::WritableWeakReference, payload)
        }
        mir::Type::ReadonlySharedReferenceAccess(payload) => {
            (SharedHandleKind::ReadonlySharedReferenceAccess, payload)
        }
        mir::Type::WritableSharedReferenceAccess(payload) => {
            (SharedHandleKind::WritableSharedReferenceAccess, payload)
        }
        _ => return None,
    };
    Some((kind, payload, nullable))
}

/// Lowers `expr` to a handle of type `expected`. `transfer` gives the handle
/// away; otherwise the result may borrow the place that stores it.
pub(super) fn expression(
    expr: &hir::Expr,
    expected: mir::Type,
    transfer: bool,
    context: &mut LoweringContext,
) -> DiagnosticResult<mir::Rvalue> {
    let value = lower(expr, expected, transfer, context)?;
    if value.ty() == expected {
        return Ok(value);
    }
    Err(vec![unsupported(
        expr.span(),
        format!(
            "expression has MIR type `{}`, expected `{expected}`",
            value.ty()
        ),
    )])
}

fn lower(
    expr: &hir::Expr,
    expected: mir::Type,
    transfer: bool,
    context: &mut LoweringContext,
) -> DiagnosticResult<mir::Rvalue> {
    if let Some(value) = materialize_checked_rvalue(expr, expected, transfer, context)? {
        return Ok(value);
    }
    let expr = unparenthesized_place(expr, context);
    if is_branching_expr(expr) {
        return lower_branching_rvalue(expr, expected, transfer, context);
    }
    if let Some((collection, index, value_type)) = lower_list_remove_at(expr, context)? {
        let value = collection_remove_at_rvalue(collection, index, value_type, expr.span())?;
        return Ok(present_as_expected(value, expected));
    }
    let value = match expr {
        hir::Expr::Grouped { span, .. } => return Err(unsafe_region::bypassed(*span)),
        hir::Expr::Null { span } => null_rvalue_for_type(expected, *span)?,
        hir::Expr::Variable { name, span } => {
            let local = context.lookup_local(name, *span)?;
            let stored = context.local_type(local);
            if transfer && !context.local_owns(local) {
                return Err(vec![unsupported(
                    *span,
                    format!("borrowed handle local `${name}` cannot be given away"),
                )]);
            }
            if non_null_match_type(stored) == (expected, true) {
                narrowed_match_local_rvalue(
                    local, stored, expected, None, transfer, *span, context,
                )?
            } else {
                local_rvalue(local, stored, transfer)
            }
        }
        hir::Expr::PropertyAccess {
            object,
            property,
            span,
            ..
        } => {
            // `$reference->referencedValue` names the object the reference
            // holds; a consumer that reads through the handle lowers the handle.
            if SharedHandleKind::SharedReference.projects_payload_property(property)
                && context.expression_type(object).is_ok_and(|object| {
                    non_null_match_type(object).0 == non_null_match_type(expected).0
                })
            {
                return lower(object, expected, transfer, context);
            }
            if transfer {
                return Err(vec![unsupported(
                    *span,
                    "moving directly out of an owned class property is not supported",
                )]);
            }
            let (object, property, stored) = lower_property_place(expr, context)?;
            borrowed_stored_property_rvalue(object, property, stored, *span)?
        }
        hir::Expr::New {
            class_type,
            args,
            shared,
            span,
        } => construct(expr, class_type, args, *shared, expected, *span, context)?,
        hir::Expr::FunctionCall { name, args, span } => {
            let signature = context.lookup_function(name, *span)?;
            let (id, borrow) = (signature.id, signature.return_borrow);
            let result = signature.return_type;
            let args = lower_call_args_with_ownership(name, args, signature, *span, context)?;
            call(id, result, borrow, args, expr.span())?
        }
        hir::Expr::MethodCall {
            object,
            method,
            args,
            null_safe,
            span,
        } => {
            if let Some(value) = operation(object, method, args, *null_safe, *span, context)? {
                value
            } else {
                let (signature, args) =
                    lower_instance_method_call(object, method, args, *span, context)?;
                call(
                    signature.id,
                    signature.return_type,
                    signature.return_borrow,
                    args,
                    expr.span(),
                )?
            }
        }
        hir::Expr::StaticCall {
            class_name,
            method,
            args,
            span,
            ..
        } => {
            let (signature, args) =
                lower_static_method_call(class_name, method, args, *span, context)?;
            call(
                signature.id,
                signature.return_type,
                signature.return_borrow,
                args,
                expr.span(),
            )?
        }
        hir::Expr::Index {
            collection,
            index,
            span,
        } => {
            if transfer {
                return Err(vec![unsupported(
                    *span,
                    "indexed handles are borrowed and cannot be moved out",
                )]);
            }
            let stored = context.expression_type(expr)?;
            let (collection, index) =
                lower_collection_index_operand(collection, index, stored, context)?;
            collection_value_rvalue(collection, index.clone(), index, stored, false, *span)?
        }
        _ => {
            return Err(vec![unsupported(
                expr.span(),
                "this shared handle expression is not supported by native compilation",
            )]);
        }
    };
    Ok(present_as_expected(value, expected))
}

fn call(
    function: mir::FunctionId,
    result: mir::ReturnType,
    return_borrow: Option<mir::ReturnBorrow>,
    args: Vec<mir::Rvalue>,
    span: Span,
) -> DiagnosticResult<mir::Rvalue> {
    let mir::ReturnType::Value(ty) = result else {
        return Err(vec![unsupported(
            span,
            "a call used as a handle returns no value",
        )]);
    };
    Ok(crate::mir::value_factory::direct_call_result(
        ty,
        function,
        args,
        return_borrow,
        span,
    ))
}

/// `shared new Class(...)` and `new WritableSharedReference(...)`.
fn construct(
    expr: &hir::Expr,
    class_type: &crate::types::TypeRef,
    args: &[hir::Argument],
    shared: bool,
    expected: mir::Type,
    span: Span,
    context: &mut LoweringContext,
) -> DiagnosticResult<mir::Rvalue> {
    match handle(expected) {
        Some((SharedHandleKind::SharedReference, payload, _)) if shared => {
            let mut ordinary = expr.clone();
            let hir::Expr::New { shared, .. } = &mut ordinary else {
                unreachable!("the matched shared construction must remain a construction")
            };
            *shared = false;
            let value = lower_rvalue_as_expected(&ordinary, payload.ty(), context)?;
            Ok(mir::Rvalue::SharedReference(
                mir::SharedReferenceExpression::New {
                    payload,
                    value: Box::new(value),
                },
            ))
        }
        Some((SharedHandleKind::WritableSharedReference, payload, _))
            if !shared
                && class_type.name == SharedHandleKind::WritableSharedReference.source_name() =>
        {
            let Some(argument) = args.first() else {
                return Err(vec![shared_ownership_runtime_unsupported(span)]);
            };
            let value = lower_rvalue_as_expected(&argument.value, payload.ty(), context)?;
            Ok(mir::Rvalue::WritableSharedReference(
                mir::WritableSharedReferenceExpression::New {
                    payload,
                    value: Box::new(value),
                },
            ))
        }
        _ => Err(vec![unsupported(
            span,
            "this construction does not produce the expected handle",
        )]),
    }
}

/// The operations a handle itself provides. The receiver's type selects them,
/// so a class may declare a method of the same name.
fn operation(
    object: &hir::Expr,
    method: &str,
    args: &[hir::Argument],
    null_safe: bool,
    span: Span,
    context: &mut LoweringContext,
) -> DiagnosticResult<Option<mir::Rvalue>> {
    use mir::Rvalue;
    use SharedHandleKind as Kind;
    if !args.is_empty() {
        return Ok(None);
    }
    let Ok(receiver) = context.expression_type(object) else {
        return Ok(None);
    };
    let Some((kind, payload, nullable)) = handle(receiver) else {
        return Ok(None);
    };
    // Flow may prove a nullable receiver present; `?->` keeps its null path.
    let nullable = nullable && null_safe;
    let access = match (kind, method) {
        (
            Kind::SharedReference | Kind::WritableSharedReference,
            "share" | "createWeakReference",
        )
        | (Kind::WeakReference | Kind::WritableWeakReference, "acquire") => None,
        (Kind::WritableSharedReference, "acquireReadonlyAccess") => Some(false),
        (Kind::WritableSharedReference, "acquireWritableAccess") => Some(true),
        _ => return Ok(None),
    };
    let receiver = if nullable {
        receiver
    } else {
        non_null_match_type(receiver).0
    };
    let value = expression(object, receiver, false, context)?;
    if let Some(writable) = access {
        return Ok(Some(match value {
            Rvalue::WritableSharedReference(value) => {
                Rvalue::SharedReferenceAccess(mir::SharedReferenceAccessExpression::Acquire {
                    payload,
                    value: Box::new(value),
                    writable,
                    span,
                })
            }
            Rvalue::NullableWritableSharedReference(value) => {
                Rvalue::NullableSharedReferenceAccess(
                    mir::NullableSharedReferenceAccessExpression::NullSafeAcquire {
                        payload,
                        value: Box::new(value),
                        writable,
                        span,
                    },
                )
            }
            _ => unreachable!("access is acquired from a writable shared reference"),
        }));
    }
    macro_rules! result {
        ($variant:ident, $expression:ident :: $operation:ident, $value:expr) => {
            Rvalue::$variant(mir::$expression::$operation {
                payload,
                value: Box::new($value),
            })
        };
    }
    let share = method == "share";
    Ok(Some(match value {
        Rvalue::SharedReference(value) if share => {
            result!(SharedReference, SharedReferenceExpression::Share, value)
        }
        Rvalue::SharedReference(value) => {
            result!(WeakReference, WeakReferenceExpression::Create, value)
        }
        Rvalue::NullableSharedReference(value) if share => result!(
            NullableSharedReference,
            NullableSharedReferenceExpression::NullSafeShare,
            value
        ),
        Rvalue::NullableSharedReference(value) => result!(
            NullableWeakReference,
            NullableWeakReferenceExpression::NullSafeCreate,
            value
        ),
        Rvalue::WritableSharedReference(value) if share => result!(
            WritableSharedReference,
            WritableSharedReferenceExpression::Share,
            value
        ),
        Rvalue::WritableSharedReference(value) => result!(
            WritableWeakReference,
            WritableWeakReferenceExpression::Create,
            value
        ),
        Rvalue::NullableWritableSharedReference(value) if share => result!(
            NullableWritableSharedReference,
            NullableWritableSharedReferenceExpression::NullSafeShare,
            value
        ),
        Rvalue::NullableWritableSharedReference(value) => result!(
            NullableWritableWeakReference,
            NullableWritableWeakReferenceExpression::NullSafeCreate,
            value
        ),
        Rvalue::WeakReference(value) => result!(
            NullableSharedReference,
            NullableSharedReferenceExpression::Acquire,
            value
        ),
        Rvalue::NullableWeakReference(value) => result!(
            NullableSharedReference,
            NullableSharedReferenceExpression::NullSafeAcquire,
            value
        ),
        Rvalue::WritableWeakReference(value) => result!(
            NullableWritableSharedReference,
            NullableWritableSharedReferenceExpression::Acquire,
            value
        ),
        Rvalue::NullableWritableWeakReference(value) => result!(
            NullableWritableSharedReference,
            NullableWritableSharedReferenceExpression::NullSafeAcquire,
            value
        ),
        _ => unreachable!("a handle operation has a strong or weak receiver"),
    }))
}

/// The typed forms consumers name when a MIR node holds one handle type.
macro_rules! typed {
    ($($name:ident: $variant:ident -> $expression:ident;)*) => {$(
        pub(super) fn $name(
            expr: &hir::Expr,
            payload: mir::SharedPayload,
            transfer: bool,
            context: &mut LoweringContext,
        ) -> DiagnosticResult<mir::$expression> {
            let ty = mir::Type::$variant(payload);
            let mir::Rvalue::$variant(value) = expression(expr, ty, transfer, context)? else {
                unreachable!("a lowered handle has its expected type")
            };
            Ok(value)
        }
    )*};
}

typed! {
    lower_shared_reference_expression: SharedReference -> SharedReferenceExpression;
    lower_weak_reference_expression: WeakReference -> WeakReferenceExpression;
    lower_writable_shared_reference_expression:
        WritableSharedReference -> WritableSharedReferenceExpression;
    lower_writable_weak_reference_expression:
        WritableWeakReference -> WritableWeakReferenceExpression;
    lower_nullable_shared_reference_expression:
        NullableSharedReference -> NullableSharedReferenceExpression;
    lower_nullable_weak_reference_expression:
        NullableWeakReference -> NullableWeakReferenceExpression;
    lower_nullable_writable_shared_reference_expression:
        NullableWritableSharedReference -> NullableWritableSharedReferenceExpression;
    lower_nullable_writable_weak_reference_expression:
        NullableWritableWeakReference -> NullableWritableWeakReferenceExpression;
}

pub(super) fn lower_shared_reference_access_expression(
    expr: &hir::Expr,
    payload: mir::SharedPayload,
    writable: bool,
    transfer: bool,
    context: &mut LoweringContext,
) -> DiagnosticResult<mir::SharedReferenceAccessExpression> {
    let ty = access_type(payload, writable, false);
    let mir::Rvalue::SharedReferenceAccess(value) = expression(expr, ty, transfer, context)? else {
        unreachable!("a lowered access object has its expected type")
    };
    Ok(value)
}

pub(super) fn lower_nullable_shared_reference_access_expression(
    expr: &hir::Expr,
    payload: mir::SharedPayload,
    writable: bool,
    transfer: bool,
    context: &mut LoweringContext,
) -> DiagnosticResult<mir::NullableSharedReferenceAccessExpression> {
    let ty = access_type(payload, writable, true);
    let mir::Rvalue::NullableSharedReferenceAccess(value) =
        expression(expr, ty, transfer, context)?
    else {
        unreachable!("a lowered nullable access object has its expected type")
    };
    Ok(value)
}

fn access_type(payload: mir::SharedPayload, writable: bool, nullable: bool) -> mir::Type {
    mir::SharedAccessType {
        payload,
        writable,
        nullable,
    }
    .into_type()
}
