//! What a generic call expects of its arguments before it is bound.
//!
//! The callee's own type parameters mean nothing at the call. An argument is
//! checked against its parameter's type only where the call already fixes that
//! type. A closure is checked against as much of its parameter's function type
//! as the call and the closure's written parameters fix, and its result then
//! fixes the rest.

use super::*;
use crate::numbering::numbered;

/// The function type a generic callee declares for a closure argument.
#[derive(Debug, Clone)]
pub(super) struct CallbackPattern {
    function: SemanticFunctionType<TypeId>,
    /// The callee's type parameters.
    parameters: Vec<String>,
    /// The type arguments known so far.
    bindings: HashMap<String, TypeId>,
    /// The callee's declared result, and what the call's own place expects.
    result: (TypeId, Option<TypeId>),
}

impl Checker<'_> {
    /// Records what a call of `callee` expects of each argument.
    /// `bindings` holds the type arguments the callee's owner fixes.
    pub(super) fn record_call_argument_types(
        &mut self,
        callee: &FunctionInfo,
        bindings: &HashMap<String, TypeId>,
        args: &[Argument],
        span: Span,
    ) {
        if callee.type_params.is_empty() {
            self.record_expected_argument_types(&callee.params, args);
            return;
        }
        // The call reports a wrong list of type arguments when it is bound.
        let reported = self.diagnostics.len();
        let stated = self.stated_type_argument_bindings("", &callee.type_params, span);
        self.diagnostics.truncate(reported);
        let mut bindings = bindings.clone();
        bindings.extend(stated);
        let parameters = callee
            .type_params
            .iter()
            .map(|parameter| parameter.name.clone())
            .collect::<Vec<_>>();
        let expected_result = self.contextual_expression_types.get(&span).copied();
        for (parameter, argument) in bound_arguments(&callee.params, args) {
            if self.type_is_fixed(parameter.ty, &parameters, &bindings) {
                let ty = self.substitute_type(parameter.ty, &bindings);
                self.record_expected_expression_type(&argument.value, ty);
                continue;
            }
            // A call checked before, under other facts, must not decide now.
            self.contextual_expression_types
                .remove(&argument.value.span());
            let (Expr::Closure(closure), Some(function)) = (
                Self::ungroup_expr(&argument.value),
                self.non_null_function_type(parameter.ty).cloned(),
            ) else {
                continue;
            };
            self.contextual_expression_types.remove(&closure.span);
            self.callback_patterns.insert(
                closure.span,
                CallbackPattern {
                    function,
                    parameters: parameters.clone(),
                    bindings: bindings.clone(),
                    result: (callee.return_ty, expected_result),
                },
            );
        }
    }

    pub(super) fn record_method_call_argument_types(
        &mut self,
        method: &MethodInfo,
        args: &[Argument],
        span: Span,
    ) {
        let template = self.method_signature_template(method);
        self.record_call_argument_types(&template, &method.enclosing_type_bindings, args, span);
    }

    /// Whether `bindings` leave none of a callee's `parameters` open in `ty`.
    fn type_is_fixed(
        &self,
        ty: TypeId,
        parameters: &[String],
        bindings: &HashMap<String, TypeId>,
    ) -> bool {
        !self.type_contains(ty, &|kind| {
            matches!(kind, TypeKind::TypeParameter(name)
                if parameters.contains(name) && !bindings.contains_key(name))
        })
    }

    /// Fixes the type arguments that the closure's written parameter types
    /// decide.
    pub(super) fn bind_callback_parameters(
        &mut self,
        mut pattern: CallbackPattern,
        parameters: &[SemanticFunctionParameter<TypeId>],
    ) -> CallbackPattern {
        for (expected, written) in pattern.function.parameters.iter().zip(parameters) {
            self.bind_callback_type(expected.ty, written.ty, &mut pattern.bindings, false);
        }
        pattern
    }

    /// Any conflict is the call's to report, once all its arguments are known.
    fn bind_callback_type(
        &mut self,
        pattern: TypeId,
        actual: TypeId,
        bindings: &mut HashMap<String, TypeId>,
        from_context: bool,
    ) {
        crate::generic_inference::infer_type_parameter_bindings(
            &mut self.types,
            &mut Default::default(),
            "",
            pattern,
            actual,
            Span::default(),
            bindings,
            from_context,
        );
    }

    /// The result type the callee expects, where it is known before the
    /// closure's body is checked.
    pub(super) fn callback_return_type(&mut self, pattern: &CallbackPattern) -> Option<TypeId> {
        let result = pattern.function.return_type;
        self.type_is_fixed(result, &pattern.parameters, &pattern.bindings)
            .then(|| self.substitute_type(result, &pattern.bindings))
    }

    /// The result type of a closure whose own result has no type yet, as `[]`
    /// and `null` have none, taken from the place the call's result goes to.
    pub(super) fn callback_return_from_context(
        &mut self,
        pattern: &CallbackPattern,
        result: TypeId,
    ) -> Option<TypeId> {
        if !self.takes_its_type_from_context(result) {
            return None;
        }
        let (declared, Some(expected)) = pattern.result else {
            return None;
        };
        let mut pattern = pattern.clone();
        self.bind_callback_type(declared, expected, &mut pattern.bindings, true);
        self.callback_return_type(&pattern)
    }

    fn takes_its_type_from_context(&self, ty: TypeId) -> bool {
        matches!(
            self.types.kind(ty),
            TypeKind::Null | TypeKind::EmptyCollection
        )
    }

    /// Whether a closure leaves open a type argument that its parameter's type
    /// needs. The call reports the type argument it cannot infer.
    pub(super) fn callback_leaves_type_argument_open(
        &self,
        parameter: TypeId,
        argument: TypeId,
    ) -> bool {
        let (Some(parameter), Some(argument)) = (
            self.non_null_function_type(parameter),
            self.non_null_function_type(argument),
        ) else {
            return false;
        };
        self.takes_its_type_from_context(argument.return_type)
            && matches!(
                self.types.kind(parameter.return_type),
                TypeKind::TypeParameter(_) | TypeKind::Unknown
            )
    }

    /// The function type the callee expects of a closure with this result.
    pub(super) fn complete_callback(
        &mut self,
        mut pattern: CallbackPattern,
        result: TypeId,
    ) -> TypeId {
        let declared = pattern.function.return_type;
        self.bind_callback_type(declared, result, &mut pattern.bindings, false);
        let ty = self.types.intern(TypeKind::Function(pattern.function));
        self.substitute_type_id(ty, &pattern.bindings)
    }
}

numbered! { CallbackPattern { function, bindings, result; parameters } }
