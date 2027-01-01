//! A function value used as another kind of function value.
//!
//! A function that may be called repeatedly also satisfies a `writable` or a
//! `once` function type, and one that raises fewer errors satisfies a type
//! that names more. The two values are called differently, so the conversion
//! creates a function value of the expected type that holds the original and
//! calls it.

use std::sync::OnceLock;

use super::*;

/// The function values one callable or property initializer creates.
#[derive(Clone, Default)]
pub(super) struct FunctionValuePlans {
    pub(super) closures: HashMap<crate::symbols::ClosureId, ClosureLoweringPlan>,
    /// Conversions by the expression whose value is converted.
    pub(super) conversions: HashMap<Span, ConversionPlan>,
}

#[derive(Clone)]
pub(super) struct ConversionPlan {
    name: String,
    pub(super) descriptor: mir::ClosureDescriptorId,
    layout: mir::ClosureEnvironmentLayoutId,
    function: mir::FunctionId,
    source: mir::FunctionTypeId,
    target: mir::FunctionTypeId,
    /// How the created value holds the original, settled where the conversion
    /// is lowered: an argument lends it, any other use gives it away.
    storage: OnceLock<mir::ClosureEnvironmentStorage>,
}

impl ConversionPlan {
    fn held(&self) -> mir::ClosureEnvironmentStorage {
        (self.storage.get().copied()).unwrap_or(mir::ClosureEnvironmentStorage::Owned)
    }
}

impl FunctionValuePlans {
    pub(super) fn of(
        block: Option<&hir::Block>,
        expression: Option<&hir::Expr>,
        context: &mut ClosurePlanBuildContext<'_>,
    ) -> DiagnosticResult<Self> {
        let conversions = &context.semantic_info.function_conversions;
        if conversions.is_empty() && context.semantic_info.closures.is_empty() {
            return Ok(Self::default());
        }
        let mut closures = Vec::new();
        let mut converted = Vec::new();
        for_each_expression(block, expression, &mut |value| {
            if let hir::Expr::Closure(closure) = value {
                closures.push((**closure).clone());
            }
            if !conversions.is_empty() && conversions.contains_key(&value.span()) {
                converted.push(value.span());
            }
        });
        converted.sort();
        converted.dedup();
        Ok(Self {
            closures: build_closure_plans(closures, context)?,
            conversions: plan(converted, context)?,
        })
    }
}

fn plan(
    sites: Vec<Span>,
    context: &mut ClosurePlanBuildContext<'_>,
) -> DiagnosticResult<HashMap<Span, ConversionPlan>> {
    let mut plans = HashMap::default();
    for span in sites {
        let source = context.semantic_info.expression_type(span);
        let target = context.semantic_info.function_conversions.get(&span);
        let (Some(source), Some(target)) = (
            source.and_then(|ty| function_type(ty, context)),
            target.and_then(|ty| function_type(ty, context)),
        ) else {
            return Err(vec![Diagnostic::new(
                "I3001",
                "checked function conversion has no concrete MIR representation",
                span,
            )]);
        };
        if source == target {
            continue;
        }
        let descriptor = mir::ClosureDescriptorId(context.descriptors.len());
        let function = mir::FunctionId(context.first_function_id + context.descriptors.len());
        let layout = mir::ClosureEnvironmentLayoutId(context.layouts.len());
        // The conversion declares no source binding.
        let binding = BindingId(usize::MAX);
        context.layouts.push(mir::ClosureEnvironmentLayout {
            id: layout,
            fields: vec![mir::ClosureEnvironmentField {
                id: mir::ClosureEnvironmentFieldId(0),
                logical_index: 0,
                physical_index: 0,
                ty: mir::Type::Function(source),
                storage: mir::ClosureEnvironmentStorage::Owned,
                source_binding: binding,
                environment_binding: binding,
            }],
            logical_release_order: vec![0],
        });
        let (line, column) = context.source.line_col(span.start);
        context.descriptors.push(mir::ClosureDescriptor {
            id: descriptor,
            source_closure: crate::symbols::ClosureId::from_span(span),
            source_instance: context.source_instance,
            function_type: target,
            entry_function: function,
            environment_layout: Some(layout),
            environment_placement: mir::ClosureEnvironmentPlacement::Heap,
            invocation_mode: context.registry.function_types[target.0].invocation_mode,
            source_span: span,
            debug_identity: format!(
                "function value at {}:{line}:{column} in {}",
                context.source.path, context.containing_name
            ),
        });
        plans.insert(
            span,
            ConversionPlan {
                name: context.function_name("function_value", plans.len()),
                descriptor,
                layout,
                function,
                source,
                target,
                storage: OnceLock::new(),
            },
        );
    }
    Ok(plans)
}

fn function_type(
    ty: &ResolvedType,
    context: &mut ClosurePlanBuildContext<'_>,
) -> Option<mir::FunctionTypeId> {
    let ty = substitute_resolved_type(ty, context.substitutions);
    match intern_resolved_collection_types(&ty, context.class_ids, context.registry)? {
        mir::Type::Function(ty) | mir::Type::NullableFunction(ty) => Some(ty),
        _ => None,
    }
}

/// Writes how each created value holds its original into the shared tables.
pub(super) fn settle_storage(
    plan: &ConversionPlan,
    descriptors: &mut [mir::ClosureDescriptor],
    layouts: &mut [mir::ClosureEnvironmentLayout],
) {
    let storage = plan.held();
    layouts[plan.layout.0].fields[0].storage = storage;
    if storage != mir::ClosureEnvironmentStorage::Owned {
        descriptors[plan.descriptor.0].environment_placement =
            mir::ClosureEnvironmentPlacement::Stack;
    }
}

/// The value of `expr` as a function value of the type `expected`, when the
/// checker accepted it there with another function type.
pub(super) fn converted(
    expr: &hir::Expr,
    expected: mir::Type,
    transfer: bool,
    context: &mut LoweringContext,
) -> DiagnosticResult<Option<mir::Rvalue>> {
    let (target, nullable) = match expected {
        mir::Type::Function(target) => (target, false),
        mir::Type::NullableFunction(target) => (target, true),
        _ => return Ok(None),
    };
    let expr = unparenthesized_place(expr, context);
    let plans = &context.function_values.conversions;
    let Some(plan) = (plans.get(&expr.span())).filter(|plan| plan.target == target) else {
        return Ok(None);
    };
    if context.expression_type(expr)? == mir::Type::NullableFunction(plan.source) {
        return convert_nullable(expr, plan, transfer, context).map(Some);
    }
    let source = mir::Type::Function(plan.source);
    let value = if transfer {
        lower_rvalue_as_expected(expr, source, context)?
    } else {
        lower_rvalue_as_borrowed(expr, source, context)?
    };
    let (local, _) = core_value::materialize_value(value, context);
    let value = create(plan, local, transfer, expr.span(), context)?;
    Ok(Some(if nullable {
        mir::Rvalue::NullableFunction(mir::NullableFunctionExpression::Present(value))
    } else {
        mir::Rvalue::Function(value)
    }))
}

/// Creates the function value of the expected type that holds `local`.
fn create(
    plan: &ConversionPlan,
    local: mir::LocalId,
    transfer: bool,
    span: Span,
    context: &mut LoweringContext,
) -> DiagnosticResult<mir::FunctionExpression> {
    let source = &context.collection_registry.function_types[plan.source.0];
    let writable = source.invocation_mode == mir::FunctionInvocationMode::Writable;
    let storage = match (transfer, writable) {
        (true, _) => mir::ClosureEnvironmentStorage::Owned,
        (false, true) => mir::ClosureEnvironmentStorage::WritableBorrow,
        (false, false) => mir::ClosureEnvironmentStorage::ReadonlyBorrow,
    };
    if *plan.storage.get_or_init(|| storage) != storage {
        return Err(vec![Diagnostic::new(
            "I3001",
            "one function conversion both lends and gives away its value",
            span,
        )]);
    }
    let capture = if transfer {
        mir::ClosureCaptureOperand::MoveValue(local_rvalue(
            local,
            mir::Type::Function(plan.source),
            true,
        ))
    } else {
        context.locals[local.0].writable |= writable;
        mir::ClosureCaptureOperand::BorrowLocal { local, writable }
    };
    Ok(mir::FunctionExpression::Create {
        function_type: plan.target,
        descriptor: plan.descriptor,
        captures: vec![capture],
        span,
    })
}

fn convert_nullable(
    expr: &hir::Expr,
    plan: &ConversionPlan,
    transfer: bool,
    context: &mut LoweringContext,
) -> DiagnosticResult<mir::Rvalue> {
    let source = mir::Type::NullableFunction(plan.source);
    let expected = mir::Type::NullableFunction(plan.target);
    let value = if transfer {
        lower_rvalue_as_expected(expr, source, context)?
    } else {
        lower_rvalue_as_borrowed(expr, source, context)?
    };
    let (original, _) = core_value::materialize_value(value, context);
    context.structure.expression_parts.insert(original);

    let present = context.create_block();
    let absent = context.create_block();
    let merge = context.create_block();
    let test = context.current_block();
    let condition = context.terminate_test(
        test,
        match_presence_condition(original, source)?,
        present,
        absent,
    );
    context.record_conditional(
        mir::StructureOrigin::Coalesce,
        expr.span(),
        condition,
        present,
        absent,
        Some(merge),
    );
    let result = context.declare_checked_call_slot(expected, true);
    context.structure.expression_parts.insert(result);

    context.current_block = Some(present);
    let value = narrowed_match_local_rvalue(
        original,
        source,
        mir::Type::Function(plan.source),
        None,
        transfer,
        expr.span(),
        context,
    )?;
    let function = context.declare_checked_call_slot(mir::Type::Function(plan.source), transfer);
    context.push_statement(mir::Statement::AssignLocal {
        target: function,
        value,
    });
    let value = create(plan, function, transfer, expr.span(), context)?;
    context.push_statement(mir::Statement::AssignLocal {
        target: result,
        value: mir::Rvalue::NullableFunction(mir::NullableFunctionExpression::Present(value)),
    });
    context.terminate_current(mir::Terminator::Jump(merge));

    context.current_block = Some(absent);
    context.push_statement(mir::Statement::AssignLocal {
        target: result,
        value: mir::Rvalue::NullableFunction(mir::NullableFunctionExpression::Null {
            function_type: plan.target,
        }),
    });
    context.terminate_current(mir::Terminator::Jump(merge));

    context.current_block = Some(merge);
    context.track_statement_owned_local(result, expected);
    Ok(local_rvalue(result, expected, transfer))
}

/// The function a converted value calls: it passes its arguments to the
/// original and returns what that returns.
pub(super) fn lower_function(
    span: Span,
    plan: &ConversionPlan,
    inputs: FunctionLoweringInputs<'_>,
) -> DiagnosticResult<mir::Function> {
    let definitions = &inputs.collection_registry.function_types;
    let source = definitions[plan.source.0].clone();
    let target = definitions[plan.target.0].clone();
    let mut context = LoweringContext::new(&inputs);
    context.return_borrow = target.return_borrow;

    let layout = Some(plan.layout);
    let hidden_environment = context.declare_synthetic_local(
        "_environment",
        target.invocation_mode == mir::FunctionInvocationMode::Writable,
        mir::Type::ClosureEnvironment(layout),
        target.invocation_mode == mir::FunctionInvocationMode::Once,
    );
    let binding = plan.held().invocation_binding(target.invocation_mode);
    let consumed = binding == mir::ClosureEnvironmentStorage::Owned;
    let mut original = context.declare_synthetic_local(
        "_function",
        binding == mir::ClosureEnvironmentStorage::WritableBorrow,
        mir::Type::Function(plan.source),
        consumed,
    );
    let capture_locals = vec![(mir::ClosureEnvironmentFieldId(0), original)];
    context.push_statement(mir::Statement::BindClosureEnvironment {
        environment: hidden_environment,
        bindings: capture_locals.clone(),
    });

    let mut params = vec![hidden_environment];
    let mut arguments = Vec::with_capacity(target.parameters.len());
    for parameter in &target.parameters {
        let take = parameter.mode == mir::FunctionParameterMode::Take;
        let writable = parameter.mode == mir::FunctionParameterMode::Writable;
        let local = context.declare_synthetic_local(
            "_argument",
            writable,
            parameter.ty,
            take && parameter.ty.requires_owned_cleanup(),
        );
        if writable {
            context.replaceable_writable_bindings.insert(local);
        }
        params.push(local);
        arguments.push(local_rvalue(local, parameter.ty, take));
    }

    if source.has_checked_transport() && !target.has_checked_transport() {
        return Err(vec![Diagnostic::new(
            "I3001",
            "a function value that can raise an error converts to one that cannot",
            span,
        )]);
    }
    if consumed && source.invocation_mode == mir::FunctionInvocationMode::Writable {
        // A repeatable writable call goes through a writable owner.
        let ty = mir::Type::Function(plan.source);
        let writable = context.declare_synthetic_local("_function", true, ty, true);
        context.push_statement(mir::Statement::AssignLocal {
            target: writable,
            value: local_rvalue(original, ty, true),
        });
        original = writable;
    }
    let callee = mir::FunctionExpression::Local {
        function_type: plan.source,
        local: original,
        transfer: source.invocation_mode == mir::FunctionInvocationMode::Once,
    };
    let result = match target.return_type {
        mir::ReturnType::Void => None,
        mir::ReturnType::Value(ty) => {
            let owned =
                user_local_type_owns_value(ty) && !ty.borrows_returned_value(source.return_borrow);
            Some((
                context.declare_call_result_slot(ty, owned, source.return_borrow),
                ty,
                owned,
            ))
        }
    };
    let returned = context.create_block();
    if source.has_checked_transport() {
        let error = context.declare_routed_error();
        let raised = context.create_block();
        context.terminate_current(mir::Terminator::CheckedIndirectCall {
            callee: callee.into(),
            function_type: plan.source,
            invocation_mode: source.invocation_mode,
            args: arguments,
            result: result.map(|(local, ..)| local),
            error,
            success: returned,
            failure: raised,
            span,
        });
        context.current_block = Some(raised);
        context.cleanup_scopes_from(0);
        context.terminate_current(mir::Terminator::PropagateError { error });
        context.structure.error_exit = Some(raised);
    } else {
        context.terminate_current(mir::Terminator::IndirectCall {
            callee: callee.into(),
            function_type: plan.source,
            invocation_mode: source.invocation_mode,
            args: arguments,
            result: result.map(|(local, ..)| local),
            continuation: returned,
            span,
        });
    }
    context.current_block = Some(returned);
    context.cleanup_scopes_from(0);
    context.terminate_current(match result {
        None => mir::Terminator::ReturnVoid,
        Some((local, ty, owned)) => mir::Terminator::Return(local_rvalue(local, ty, owned)),
    });
    let body = context.finish()?;
    Ok(closure_function(
        ClosureFunctionParts {
            name: plan.name.clone(),
            descriptor: plan.descriptor,
            function: plan.function,
            environment_layout: layout,
            source_span: span,
            hidden_environment,
            capture_locals,
            params,
        },
        definitions[plan.target.0].clone(),
        body,
    ))
}
