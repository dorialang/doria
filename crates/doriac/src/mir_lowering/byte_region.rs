use super::*;

pub(super) const fn is_type(ty: mir::Type) -> bool {
    matches!(ty, mir::Type::Region(_) | mir::Type::NullableRegion(_))
}

/// Whether a property access names a field of a class, and not a value the
/// compiler derives, such as `$text->byteRegion`.
fn names_stored_property(
    expr: &hir::Expr,
    context: &LoweringContext<'_>,
) -> DiagnosticResult<bool> {
    let hir::Expr::PropertyAccess { object, .. } = expr else {
        return Ok(false);
    };
    Ok(!matches!(
        context.expression_type(object)?,
        mir::Type::String | mir::Type::Region(_) | mir::Type::Collection(_)
    ))
}

/// The place of a region a class holds. A writable region stays in its
/// property, so reading it lends the descriptor.
fn stored_property(
    expr: &hir::Expr,
    transfer: bool,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<(mir::LocalId, crate::class_layout::PropertyId, mir::Type)> {
    if transfer {
        return Err(vec![unsupported(
            expr.span(),
            "a region property is borrowed and cannot be given away directly",
        )]);
    }
    lower_property_place(expr, context)
}

pub(super) fn expression(
    expr: &hir::Expr,
    kind: mir::RegionType,
    transfer: bool,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<mir::RegionExpression> {
    let transfer = transfer && kind.is_writable();
    if let Some(mir::Rvalue::Region(value)) =
        materialize_checked_rvalue(expr, mir::Type::Region(kind), transfer, context)?
    {
        return Ok(value);
    }
    if is_branching_expr(expr) {
        let mir::Rvalue::Region(value) =
            lower_branching_rvalue(expr, mir::Type::Region(kind), transfer, context)?
        else {
            unreachable!("region branch has the checked region type")
        };
        return Ok(value);
    }
    if let Some((collection, index, ty)) = lower_list_remove_at(expr, context)? {
        if ty != mir::Type::Region(kind) {
            return Err(vec![unsupported(
                expr.span(),
                "region removal changes its checked type",
            )]);
        }
        return Ok(mir::RegionExpression::CollectionIndex {
            kind,
            collection,
            index: Box::new(index),
            index_span: expr.span(),
            positional: false,
            remove: true,
        });
    }
    match expr {
        hir::Expr::Grouped { span, .. } if context.unsafe_region_fact(*span).is_some() => {
            Err(unsafe_region::bypassed(*span))
        }
        hir::Expr::Grouped { expr, .. } => expression(expr, kind, transfer, context),
        hir::Expr::Index {
            collection, index, ..
        } => {
            let (collection, index) = lower_collection_index_operand(
                collection,
                index,
                mir::Type::Region(kind),
                context,
            )?;
            Ok(mir::RegionExpression::CollectionIndex {
                kind,
                collection,
                index: Box::new(index),
                index_span: expr.span(),
                positional: false,
                remove: false,
            })
        }
        hir::Expr::PropertyAccess {
            null_safe: false, ..
        } if names_stored_property(expr, context)? => {
            let (object, property, ty) = stored_property(expr, transfer, context)?;
            match ty {
                mir::Type::Region(actual) if actual == kind => {
                    Ok(mir::RegionExpression::Property {
                        kind,
                        object,
                        property,
                    })
                }
                // Checking proved the property present here.
                mir::Type::NullableRegion(actual) if actual == kind => {
                    Ok(mir::RegionExpression::AssumePresent {
                        kind,
                        value: Box::new(mir::NullableRegionExpression::Property {
                            kind,
                            object,
                            property,
                        }),
                    })
                }
                _ => Err(vec![unsupported(
                    expr.span(),
                    "region property has another checked type",
                )]),
            }
        }
        hir::Expr::Variable { name, span } => {
            let local = context.lookup_local(name, *span)?;
            match context.local_type(local) {
                mir::Type::Region(actual) if actual == kind => Ok(mir::RegionExpression::Local {
                    kind,
                    local,
                    transfer,
                }),
                mir::Type::NullableRegion(actual) if actual == kind => {
                    Ok(mir::RegionExpression::AssumePresent {
                        kind,
                        value: Box::new(mir::NullableRegionExpression::Local {
                            kind,
                            local,
                            transfer,
                        }),
                    })
                }
                _ => Err(vec![unsupported(
                    *span,
                    "byte region local has another checked type",
                )]),
            }
        }
        // `$text->byteRegion` (decision log entry 49): the whole string as a
        // readonly region. The receiver stays a borrowed place, so the view
        // retains it exactly as a `Bytes` region retains its storage.
        hir::Expr::PropertyAccess {
            object,
            property,
            null_safe: false,
            take: false,
            span,
        } if property == "byteRegion" && context.expression_type(object)? == mir::Type::String => {
            if kind.is_writable() {
                return Err(vec![unsupported(
                    *span,
                    "a string's byte region is readonly",
                )]);
            }
            let source = lower_call_argument(
                object,
                mir::Type::String,
                mir::FunctionParameterMode::Readonly,
                context,
            )?;
            // A literal or constant gets a place, which owns the bytes for as
            // long as the region reads them.
            let source = match source {
                mir::Rvalue::String(
                    mir::StringExpression::Literal(_) | mir::StringExpression::Constant { .. },
                ) => {
                    let (local, ty) = core_value::materialize_value(source, context);
                    local_rvalue(local, ty, false)
                }
                source => source,
            };
            let int = IntegerType::Int64;
            let length = mir::Rvalue::Value(mir::ValueExpression::Integer(
                mir::IntegerExpression::use_operand(
                    int,
                    mir::Operand::StringIntrinsic(Box::new(mir::StringIntrinsicCall {
                        kind: mir::StringIntrinsicKind::ByteLength,
                        args: vec![source.clone()],
                        result: mir::Type::Scalar(mir::ScalarType::Integer(int)),
                        span: *span,
                        argument_spans: vec![object.span()],
                    })),
                ),
            ));
            let offset = mir::Rvalue::Value(mir::ValueExpression::Integer(
                mir::IntegerExpression::constant(crate::numeric::IntegerValue::from_bits(int, 0)),
            ));
            Ok(mir::RegionExpression::Region {
                kind,
                source: Box::new(source),
                offset: Box::new(offset),
                length: Box::new(length),
                span: *span,
            })
        }
        hir::Expr::MethodCall {
            object,
            method,
            args,
            span,
            null_safe: false,
        } if matches!(method.as_str(), "getRegion" | "getWritableRegion")
            && matches!(
                context.expression_type(object)?,
                mir::Type::Region(_) | mir::Type::Collection(_)
            ) =>
        {
            let source_type = context.expression_type(object)?;
            // Use the common argument place/temporary machinery so receiver
            // evaluation precedes arguments without losing its access mode.
            let source = lower_call_argument(
                object,
                source_type,
                if kind.is_writable() {
                    mir::FunctionParameterMode::Writable
                } else {
                    mir::FunctionParameterMode::Readonly
                },
                context,
            )?;
            form(kind, source, args, *span, context)
        }
        hir::Expr::StaticCall {
            class_name,
            method,
            args,
            span,
        } if method == crate::byte_intrinsics::FROM_POINTER
            && crate::byte_intrinsics::RegionCompanion::from_class_name(class_name).is_some() =>
        {
            from_pointer(kind, args, *span, context)
        }
        _ => {
            let (signature, args) = call(expr, context)?;
            Ok(mir::RegionExpression::Call {
                span: expr.span(),
                kind,
                function: signature.id,
                args,
                return_borrow: signature.return_borrow,
            })
        }
    }
}

pub(super) fn nullable_expression(
    expr: &hir::Expr,
    kind: mir::RegionType,
    transfer: bool,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<mir::NullableRegionExpression> {
    let transfer = transfer && kind.is_writable();
    if let Some(mir::Rvalue::NullableRegion(value)) =
        materialize_checked_rvalue(expr, mir::Type::NullableRegion(kind), transfer, context)?
    {
        return Ok(value);
    }
    if is_branching_expr(expr) {
        let mir::Rvalue::NullableRegion(value) =
            lower_branching_rvalue(expr, mir::Type::NullableRegion(kind), transfer, context)?
        else {
            unreachable!("nullable region branch has the checked region type")
        };
        return Ok(value);
    }
    if let Some((collection, key, stored, access)) =
        lower_collection_nullable_property(expr, context)?
    {
        if !nullable_collection_value_matches(stored, mir::Type::Region(kind)) {
            return Err(vec![unsupported(
                expr.span(),
                "nullable region access changes its checked type",
            )]);
        }
        return Ok(mir::NullableRegionExpression::CollectionGet {
            kind,
            collection,
            key: Box::new(key),
            index_span: expr.span(),
            access,
        });
    }
    if let hir::Expr::MethodCall {
        object,
        method,
        args,
        null_safe: false,
        ..
    } = unparenthesized_place(expr, context)
    {
        if let Some((collection, key, stored, access)) =
            lower_dictionary_get(object, method, args, context)?
        {
            if !nullable_collection_value_matches(stored, mir::Type::Region(kind)) {
                return Err(vec![unsupported(
                    expr.span(),
                    "nullable region access changes its checked type",
                )]);
            }
            return Ok(mir::NullableRegionExpression::CollectionGet {
                kind,
                collection,
                key: Box::new(key),
                index_span: expr.span(),
                access,
            });
        }
    }
    if let Some((collection, index, ty)) = lower_list_remove_at(expr, context)? {
        let value = collection_remove_at_rvalue(collection, index, ty, expr.span())?;
        if let mir::Rvalue::NullableRegion(value) = value {
            return Ok(value);
        }
        if let mir::Rvalue::Region(value) = value {
            return Ok(mir::NullableRegionExpression::Present(value));
        }
        return Err(vec![unsupported(
            expr.span(),
            "nullable region removal changes its checked type",
        )]);
    }
    match expr {
        hir::Expr::Null { .. } => Ok(mir::NullableRegionExpression::Null { kind }),
        hir::Expr::Grouped { span, .. } if context.unsafe_region_fact(*span).is_some() => {
            Err(unsafe_region::bypassed(*span))
        }
        hir::Expr::Grouped { expr, .. } => nullable_expression(expr, kind, transfer, context),
        hir::Expr::Index {
            collection, index, ..
        } if context.expression_type(expr)? == mir::Type::NullableRegion(kind) => {
            let (collection, index) = lower_collection_index_operand(
                collection,
                index,
                mir::Type::NullableRegion(kind),
                context,
            )?;
            Ok(mir::NullableRegionExpression::CollectionIndex {
                kind,
                collection,
                index: Box::new(index),
                index_span: expr.span(),
                positional: false,
                remove: false,
            })
        }
        hir::Expr::PropertyAccess {
            null_safe: false, ..
        } if context.expression_type(expr)? == mir::Type::NullableRegion(kind)
            && names_stored_property(expr, context)? =>
        {
            let (object, property, ty) = stored_property(expr, transfer, context)?;
            if ty != mir::Type::NullableRegion(kind) {
                return Err(vec![unsupported(
                    expr.span(),
                    "nullable region property has another checked type",
                )]);
            }
            Ok(mir::NullableRegionExpression::Property {
                kind,
                object,
                property,
            })
        }
        hir::Expr::Variable { name, span } => {
            let local = context.lookup_local(name, *span)?;
            match context.local_type(local) {
                mir::Type::NullableRegion(actual) if actual == kind => {
                    Ok(mir::NullableRegionExpression::Local {
                        kind,
                        local,
                        transfer,
                    })
                }
                mir::Type::Region(actual) if actual == kind => Ok(
                    mir::NullableRegionExpression::Present(mir::RegionExpression::Local {
                        kind,
                        local,
                        transfer,
                    }),
                ),
                _ => Err(vec![unsupported(
                    *span,
                    "nullable byte region local has another checked type",
                )]),
            }
        }
        _ if context.expression_type(expr)? == mir::Type::Region(kind) => {
            expression(expr, kind, transfer, context).map(mir::NullableRegionExpression::Present)
        }
        _ => {
            let (signature, args) = call(expr, context)?;
            // A constrained call can select an implementation that narrows the
            // requirement's nullable region to a present one.
            if signature.return_type == mir::ReturnType::Value(mir::Type::Region(kind)) {
                return Ok(mir::NullableRegionExpression::Present(
                    mir::RegionExpression::Call {
                        span: expr.span(),
                        kind,
                        function: signature.id,
                        args,
                        return_borrow: signature.return_borrow,
                    },
                ));
            }
            Ok(mir::NullableRegionExpression::Call {
                span: expr.span(),
                kind,
                function: signature.id,
                args,
                return_borrow: signature.return_borrow,
            })
        }
    }
}

/// `copyFrom` of a writable byte or typed array region. The receiver is
/// evaluated first and borrowed writable for the copy only; the source is a
/// readonly region argument. Neither region outlives the expression.
pub(super) fn copy_from(
    expr: &hir::Expr,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<Option<mir::IntegerExpression>> {
    let hir::Expr::MethodCall {
        object,
        method,
        args,
        span,
        null_safe: false,
    } = expr
    else {
        return Ok(None);
    };
    // A byte region or a typed array region; the source views the same
    // elements with readonly access.
    let destination_type = match context.expression_type(object)? {
        mir::Type::Region(region) if method == "copyFrom" && region.is_writable() => region,
        _ => return Ok(None),
    };
    let destination = lower_call_argument(
        object,
        mir::Type::Region(destination_type),
        mir::FunctionParameterMode::Writable,
        context,
    )?;
    copy_region(destination, destination_type, args, *span, context).map(Some)
}

/// The copy into the writable region `destination` of `destination_type`
/// from the one readonly source region in `args`, which views the same
/// elements. Elements that are plain bytes move as one block; every other
/// element is duplicated by the rule the other preserving collection
/// operations follow (Decisions 0100 and 0134) and replaces the element it
/// lands on, as an indexed write does.
fn copy_region(
    destination: mir::Rvalue,
    destination_type: mir::RegionType,
    args: &[hir::Argument],
    span: Span,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<mir::IntegerExpression> {
    let [source] = argument_values(args)[..] else {
        return Err(vec![unsupported(
            span,
            "copyFrom expects one source region",
        )]);
    };
    let source = lower_call_argument(
        source,
        mir::Type::Region(destination_type.with_access(mir::ByteRegionKind::Readonly)),
        mir::FunctionParameterMode::Readonly,
        context,
    )?;
    let element = destination_type
        .array
        .map(|array| context.collection_type(array).value);
    let Some(element) =
        element.filter(|element| !crate::native_abi::element_copies_as_bytes(*element))
    else {
        return Ok(mir::IntegerExpression::CopyRegion {
            destination: Box::new(destination),
            source: Box::new(source),
            span,
        });
    };
    let (destination, _) = core_value::materialize_value(destination, context);
    context.locals[destination.0].writable = true;
    let (source, _) = core_value::materialize_value(source, context);
    let copied = core_collection::walk_shared_positions(
        [destination, source].map(mir::Operand::RegionLength),
        span,
        context,
        |position, context| {
            let value = core_collection::value_at(source, position, element, span, context)?;
            let value = core_value::duplicate(value, span, context)?;
            context.push_statement(mir::Statement::AssignCollectionIndex {
                index_span: span,
                collection: destination,
                index: collection_offset_rvalue(position),
                positional: true,
                value,
            });
            Ok(())
        },
    )?;
    Ok(local_integer_expression(copied, IntegerType::Int64))
}

/// `WritableByteRegion::copyWithin(offset, length, destination)`: one
/// statement over the writable receiver local, so validation sees a single
/// write; the backend checks both ranges and moves the bytes with memmove.
pub(super) fn copy_within(
    expr: &hir::Expr,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<bool> {
    let hir::Expr::MethodCall {
        object,
        method,
        args,
        span,
        null_safe: false,
    } = expr
    else {
        return Ok(false);
    };
    if method != "copyWithin"
        || context.expression_type(object)?
            != mir::Type::Region(mir::RegionType {
                access: mir::ByteRegionKind::Writable,
                array: None,
            })
    {
        return Ok(false);
    }
    let region = local(object, true, context)?;
    copy_within_on(region, args, *span, context)?;
    Ok(true)
}

/// `copyWithin` on the writable byte region in `region`.
fn copy_within_on(
    region: mir::LocalId,
    args: &[hir::Argument],
    span: Span,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<()> {
    let names = args
        .iter()
        .map(|arg| arg.name.as_ref().map(|name| name.text.as_str()))
        .collect::<Vec<_>>();
    let bound = crate::arg_binding::bind_arguments(
        &["offset", "length", "destination"],
        &[false, false, false],
        &names,
    );
    let mut operands = [None, None, None];
    let int_type = mir::Type::Scalar(mir::ScalarType::Integer(IntegerType::Int64));
    for (position, argument) in args.iter().enumerate() {
        let Some(parameter) = bound.arg_to_param[position] else {
            return Err(vec![unsupported(
                span,
                "copyWithin argument has no checked parameter",
            )]);
        };
        let value = lower_rvalue_as_expected(&argument.value, int_type, context)?;
        let (local, ty) = core_value::materialize_value(value, context);
        operands[parameter] = Some(local_rvalue(local, ty, false));
    }
    let [Some(offset), Some(length), Some(destination)] = operands else {
        return Err(vec![unsupported(
            span,
            "copyWithin requires offset, length and destination arguments",
        )]);
    };
    context.push_statement(mir::Statement::CopyWithinByteRegion {
        region,
        offset,
        length,
        destination,
        span,
    });
    Ok(())
}

fn form(
    kind: mir::RegionType,
    source: mir::Rvalue,
    args: &[hir::Argument],
    span: Span,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<mir::RegionExpression> {
    let names = args
        .iter()
        .map(|arg| arg.name.as_ref().map(|name| name.text.as_str()))
        .collect::<Vec<_>>();
    let bound = crate::arg_binding::bind_arguments(&["offset", "length"], &[false, false], &names);
    let mut operands = [None, None];
    let int_type = mir::Type::Scalar(mir::ScalarType::Integer(IntegerType::Int64));
    for (position, argument) in args.iter().enumerate() {
        let Some(parameter) = bound.arg_to_param[position] else {
            return Err(vec![unsupported(
                span,
                "byte region argument has no checked parameter",
            )]);
        };
        let value = lower_rvalue_as_expected(&argument.value, int_type, context)?;
        let (local, ty) = core_value::materialize_value(value, context);
        operands[parameter] = Some(local_rvalue(local, ty, false));
    }
    let [Some(offset), Some(length)] = operands else {
        return Err(vec![unsupported(
            span,
            "byte region requires checked offset and length arguments",
        )]);
    };
    Ok(mir::RegionExpression::Region {
        kind,
        source: Box::new(source),
        offset: Box::new(offset),
        length: Box::new(length),
        span,
    })
}

/// `ByteRegion::fromPointer($owner, $pointer, $length)` and its siblings
/// (Decision 0148 section 10): a pointer operation checks the range, and
/// the region over it borrows the owner, a checked place, exactly as a
/// region borrows its source.
fn from_pointer(
    kind: mir::RegionType,
    args: &[hir::Argument],
    span: Span,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<mir::RegionExpression> {
    let names = args
        .iter()
        .map(|arg| arg.name.as_ref().map(|name| name.text.as_str()))
        .collect::<Vec<_>>();
    let bound = crate::byte_intrinsics::from_pointer_binding(&names);
    let [Some(owner), Some(pointer), Some(length)] = bound.param_to_arg[..] else {
        return Err(vec![unsupported(
            span,
            "a region over foreign memory has checked owner, pointer and length arguments",
        )]);
    };
    let owner_value = &args[owner].value;
    let owner = lower_call_argument(
        owner_value,
        context.expression_type(owner_value)?,
        if kind.is_writable() {
            mir::FunctionParameterMode::Writable
        } else {
            mir::FunctionParameterMode::Readonly
        },
        context,
    )?;
    let (stride, align) = foreign_layout(kind, span, context)?;
    let pointer = super::foreign::materialize_pointer(&args[pointer].value, context)?;
    let int = IntegerType::Int64;
    let length = lower_integer_expression(&args[length].value, context)?;
    let length_local = context.declare_temp(false, int);
    context.push_statement(mir::Statement::AssignLocal {
        target: length_local,
        value: mir::Rvalue::Value(mir::ValueExpression::Integer(length)),
    });
    let data = context.declare_return_temp(super::foreign::POINTER, false);
    context.push_statement(mir::Statement::Pointer {
        target: Some(data),
        operation: mir::PointerOperation::ForeignRange {
            pointer,
            length: mir::IntegerExpression::use_operand(int, mir::Operand::Local(length_local)),
            stride,
            align,
        },
        span,
    });
    Ok(mir::RegionExpression::Foreign {
        kind,
        owner: Box::new(owner),
        data,
        length: length_local,
    })
}

/// Whether `ty` is a byte region, whose elements are bytes read and written
/// through `RegionIndex` and `AssignRegionIndex`. A typed array region is a
/// collection place instead: its elements are those of the `T[]` it views
/// (`mir::Type::element_collection`).
pub(super) const fn is_byte_region(ty: mir::Type) -> bool {
    matches!(ty, mir::Type::Region(region) if region.array.is_none())
}

pub(super) const BYTE: mir::ScalarType = mir::ScalarType::Integer(IntegerType::UInt8);

/// The size and alignment of the elements of `region` in memory C reads:
/// one byte for a byte region, and the element's C layout for a typed array
/// region, whose elements checking proved FFI-safe where an address of them
/// exists (Decision 0148 section 7).
fn foreign_layout(
    region: mir::RegionType,
    span: Span,
    context: &LoweringContext<'_>,
) -> DiagnosticResult<(u64, u64)> {
    let Some(array) = region.array else {
        return Ok((1, 1));
    };
    let element = context.collection_type(array).value;
    crate::native_abi::foreign_element_layout(element)
        .map(|(stride, align)| (stride as u64, align as u64))
        .ok_or_else(|| {
            vec![unsupported(
                span,
                format!("a region element C reads has a C layout; `{element}` has none"),
            )]
        })
}

/// The address of the first element of the region in `region`, of
/// `region_type`, for C (Decision 0148 section 7). A typed array stores a
/// scalar at its own width and a foreign struct or union at its C size,
/// each aligned as C aligns it.
pub(super) fn pointer(
    region: mir::LocalId,
    region_type: mir::RegionType,
    span: Span,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<mir::LocalId> {
    let (_, align) = foreign_layout(region_type, span, context)?;
    let target = context.declare_return_temp(super::foreign::POINTER, false);
    context.push_statement(mir::Statement::Pointer {
        target: Some(target),
        operation: mir::PointerOperation::RegionData { region, align },
        span,
    });
    Ok(target)
}

/// A region member that `?->` reaches on a nullable region, or the region
/// formation of a nullable `Bytes` or `T[]`.
#[derive(Clone, Copy)]
enum NullSafeOperation {
    Length,
    Form(mir::RegionType),
    CopyFrom,
    CopyWithin,
    Pointer,
}

/// The receiver and parts of a [`null_safe_operation`].
struct NullSafeMember<'e> {
    object: &'e hir::Expr,
    operation: NullSafeOperation,
    args: &'e [hir::Argument],
    span: Span,
}

/// `?->` on `?ByteRegion`, `?WritableByteRegion`, `?ArrayRegion<T>` or
/// `?WritableArrayRegion<T>` (`length`, `pointer`, `writablePointer`,
/// `getRegion`, `getWritableRegion`, `copyFrom` and `copyWithin`), and
/// `?->getRegion` and `?->getWritableRegion` on `?Bytes` or `?T[]`
/// (Decision 0110; Decision 0148 sections 7 and 8): its receiver and parts,
/// or `None` when `expr` is not one.
fn null_safe_operation<'e>(
    expr: &'e hir::Expr,
    context: &LoweringContext<'_>,
) -> DiagnosticResult<Option<NullSafeMember<'e>>> {
    let (object, name, args, span, method) = match unparenthesized_place(expr, context) {
        hir::Expr::MethodCall {
            object,
            method,
            args,
            span,
            null_safe: true,
        } => (
            object.as_ref(),
            method.as_str(),
            args.as_slice(),
            *span,
            true,
        ),
        hir::Expr::PropertyAccess {
            object,
            property,
            null_safe: true,
            take: false,
            span,
            ..
        } => (object.as_ref(), property.as_str(), &[][..], *span, false),
        _ => return Ok(None),
    };
    let region = match context.expression_type(object)? {
        mir::Type::NullableRegion(_) => true,
        mir::Type::NullableCollection(_) => false,
        _ => return Ok(None),
    };
    let operation = match (name, method) {
        ("getRegion" | "getWritableRegion", true) => match context.expression_type(expr)? {
            mir::Type::NullableRegion(kind) => NullSafeOperation::Form(kind),
            _ => return Ok(None),
        },
        ("length", false) if region => NullSafeOperation::Length,
        ("copyFrom", true) if region => NullSafeOperation::CopyFrom,
        ("copyWithin", true) if region => NullSafeOperation::CopyWithin,
        ("pointer" | "writablePointer", false) if region => NullSafeOperation::Pointer,
        _ => return Ok(None),
    };
    Ok(Some(NullSafeMember {
        object,
        operation,
        args,
        span,
    }))
}

/// The value of a [`null_safe_operation`] as `expected`: the member's
/// value when the receiver is present and null otherwise, through the
/// null-safe call path class members use. `None` when `expr` is not one.
pub(super) fn null_safe_member(
    expr: &hir::Expr,
    expected: mir::Type,
    consume_result: bool,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<Option<mir::Rvalue>> {
    let Some(NullSafeMember {
        object,
        operation,
        args,
        span,
    }) = null_safe_operation(expr, context)?
    else {
        return Ok(None);
    };
    let result = context.expression_type(expr)?;
    let (local, ty, transfer) = null_safe_call(
        object,
        operation,
        args,
        span,
        Some((result, consume_result)),
        context,
    )?
    .expect("a null-safe region member has a value");
    convert_call_result(local, ty, expected, transfer, span, context).map(Some)
}

/// A [`null_safe_operation`] whose value a statement discards; `false`
/// when `expr` is not one.
pub(super) fn null_safe_statement(
    expr: &hir::Expr,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<bool> {
    let Some(NullSafeMember {
        object,
        operation,
        args,
        span,
    }) = null_safe_operation(expr, context)?
    else {
        return Ok(false);
    };
    null_safe_call(object, operation, args, span, None, context)?;
    Ok(true)
}

/// `operation` on the nullable receiver `object`, evaluated once: it runs
/// on the present region or collection, and `result`, if any, is null when
/// the receiver is null.
fn null_safe_call(
    object: &hir::Expr,
    operation: NullSafeOperation,
    args: &[hir::Argument],
    span: Span,
    result: Option<(mir::Type, bool)>,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<Option<(mir::LocalId, mir::Type, bool)>> {
    let source_type = context.expression_type(object)?;
    let present_type = non_null_match_type(source_type).0;
    let source = lower_rvalue_as_borrowed(object, source_type, context)?;
    let selection = context.coalesce_selection(object);
    let writable = context
        .semantic_info
        .writable_object_paths
        .contains(&object.span());
    let value_wanted = result.is_some();
    materialize_null_safe_call(
        source,
        selection,
        writable,
        None,
        span,
        result,
        |source, context| {
            let present = narrowed_match_local_rvalue(
                source,
                source_type,
                present_type,
                None,
                false,
                span,
                context,
            )?;
            let region_local = |present, writable, context: &mut LoweringContext<'_>| {
                let (local, _) = core_value::materialize_value(present, context);
                context.locals[local.0].writable = writable;
                local
            };
            let int = mir::ScalarType::Integer(IntegerType::Int64);
            let value = match (operation, present_type) {
                (NullSafeOperation::Form(kind), _) => {
                    let value = mir::Rvalue::Region(form(kind, present, args, span, context)?);
                    let (local, ty) = core_value::materialize_value(value, context);
                    return Ok(Some((local, ty, kind.is_writable())));
                }
                (NullSafeOperation::Length, _) => {
                    let region = region_local(present, false, context);
                    mir::Rvalue::Value(value_expression_from_operand(
                        int,
                        mir::Operand::RegionLength(region),
                    ))
                }
                (NullSafeOperation::CopyFrom, mir::Type::Region(region_type)) => {
                    let copy = copy_region(present, region_type, args, span, context)?;
                    mir::Rvalue::Value(mir::ValueExpression::Integer(copy))
                }
                (NullSafeOperation::CopyWithin, _) => {
                    let region = region_local(present, true, context);
                    copy_within_on(region, args, span, context)?;
                    return Ok(None);
                }
                (NullSafeOperation::Pointer, mir::Type::Region(region_type)) => {
                    let region = region_local(present, false, context);
                    let target = pointer(region, region_type, span, context)?;
                    local_rvalue(target, super::foreign::POINTER, false)
                }
                _ => {
                    return Err(vec![unsupported(
                        span,
                        "a null-safe region member has a present region receiver",
                    )])
                }
            };
            if !value_wanted {
                lower_discarded_rvalue(value, context);
                return Ok(None);
            }
            let (local, ty) = core_value::materialize_value(value, context);
            Ok(Some((local, ty, false)))
        },
        context,
    )
}

fn call(
    expr: &hir::Expr,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<(FunctionSignature, Vec<mir::Rvalue>)> {
    match expr {
        hir::Expr::FunctionCall { name, args, span } => {
            let signature = context.lookup_function(name, *span)?;
            let args =
                lower_call_args_with_ownership(name, args, signature.clone(), *span, context)?;
            Ok((signature, args))
        }
        hir::Expr::MethodCall {
            object,
            method,
            args,
            span,
            null_safe: false,
        } => lower_instance_method_call(object, method, args, *span, context),
        hir::Expr::StaticCall {
            class_name,
            method,
            args,
            span,
            ..
        } => lower_static_method_call(class_name, method, args, *span, context),
        _ => Err(vec![unsupported(
            expr.span(),
            "checked byte region expression has no MIR lowering",
        )]),
    }
}

pub(super) fn local(
    expr: &hir::Expr,
    writable: bool,
    context: &mut LoweringContext<'_>,
) -> DiagnosticResult<mir::LocalId> {
    let mir::Type::Region(kind) = context.expression_type(expr)? else {
        return Err(vec![unsupported(
            expr.span(),
            "byte region access requires a present region",
        )]);
    };
    if let hir::Expr::Variable { name, span } = unparenthesized_place(expr, context) {
        let local = context.lookup_local(name, *span)?;
        if context.local_type(local) == mir::Type::Region(kind) {
            return Ok(local);
        }
    }
    let value = mir::Rvalue::Region(expression(expr, kind, false, context)?);
    let (local, _) = core_value::materialize_value(value, context);
    context.locals[local.0].writable = writable;
    Ok(local)
}
