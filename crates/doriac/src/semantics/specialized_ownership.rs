//! Recheck ownership and provenance for concrete generic bodies.

use super::*;
use crate::ownership::{self, OwnershipAnalysisContext};
use std::borrow::Cow;
use std::sync::Arc;

pub(crate) use super::callable_contracts::Instance;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    bindings: HashMap<BindingId, BindingOwnership>,
    closures: HashMap<ClosureId, ownership::ClosureOwnershipInfo>,
    retained_callables: HashMap<Span, ownership::RetainedCallableInfo>,
    writable_borrow_sources: HashSet<Span>,
}

pub(crate) type FactsByInstance = HashMap<Instance, Arc<Facts>>;

impl SemanticInfo {
    pub(crate) fn callable_views(&self) -> CallableViews<'_> {
        CallableViews {
            program: self,
            view: None,
            writable_borrow_sources: crate::source::SpanIndex::default(),
            applied: Vec::new(),
        }
    }
}

/// The checked program as one concrete callable sees it: its own bindings,
/// closures and retained sources, and every other declaration's facts as the
/// program has them.
pub(crate) struct CallableViews<'a> {
    program: &'a SemanticInfo,
    /// One copy for the whole program, made at the first callable that has
    /// facts of its own. Selecting another callable restores what this one
    /// replaced.
    view: Option<Box<SemanticInfo>>,
    /// The program's own, made with the view.
    writable_borrow_sources: crate::source::SpanIndex<()>,
    applied: Vec<Applied>,
}

struct Applied {
    declaration: Span,
    facts: Option<Arc<Facts>>,
}

impl CallableViews<'_> {
    pub(crate) fn select(
        &mut self,
        declaration: Span,
        substitutions: &HashMap<String, ResolvedType>,
    ) -> &SemanticInfo {
        let instance = Instance::new(declaration, substitutions);
        let facts = self.program.specialized_ownership.get(&instance);
        let returned = self.program.specialized_return_borrows.get(&instance);
        if facts.is_none() && returned.is_none() {
            return self.program;
        }
        let program = self.program;
        if self.view.is_none() {
            self.writable_borrow_sources = crate::source::SpanIndex::new(
                program
                    .writable_borrow_sources
                    .iter()
                    .map(|span| (*span, ())),
            );
        }
        let view = self.view.get_or_insert_with(|| Box::new(program.clone()));
        for applied in self.applied.drain(..) {
            applied.restore(program, &self.writable_borrow_sources, view);
        }
        match returned {
            Some(Some(borrow)) => {
                view.return_borrows.insert(declaration, *borrow);
            }
            Some(None) => {
                view.return_borrows.remove(&declaration);
            }
            None => {}
        }
        if let Some(facts) = facts {
            for (id, ownership) in &facts.bindings {
                if let Some(binding) = view.binding_resolution.declarations_by_id.get_mut(id) {
                    binding.ownership = *ownership;
                }
            }
            view.closure_ownership.extend(facts.closures.clone());
            view.retained_callables
                .extend(facts.retained_callables.clone());
            for (span, ()) in self.writable_borrow_sources.within(declaration) {
                view.writable_borrow_sources.remove(span);
            }
            view.writable_borrow_sources
                .extend(&facts.writable_borrow_sources);
        }
        self.applied.push(Applied {
            declaration,
            facts: facts.cloned(),
        });
        view
    }
}

impl Applied {
    fn restore(
        self,
        program: &SemanticInfo,
        writable_borrow_sources: &crate::source::SpanIndex<()>,
        view: &mut SemanticInfo,
    ) {
        fn entry<K: Copy + Eq + std::hash::Hash, V: Clone>(
            view: &mut HashMap<K, V>,
            program: &HashMap<K, V>,
            key: K,
        ) {
            match program.get(&key) {
                Some(value) => view.insert(key, value.clone()),
                None => view.remove(&key),
            };
        }
        entry(
            &mut view.return_borrows,
            &program.return_borrows,
            self.declaration,
        );
        let Some(facts) = self.facts else { return };
        for id in facts.bindings.keys() {
            entry(
                &mut view.binding_resolution.declarations_by_id,
                &program.binding_resolution.declarations_by_id,
                *id,
            );
        }
        for id in facts.closures.keys() {
            entry(&mut view.closure_ownership, &program.closure_ownership, *id);
        }
        for span in facts.retained_callables.keys() {
            entry(
                &mut view.retained_callables,
                &program.retained_callables,
                *span,
            );
        }
        for span in &facts.writable_borrow_sources {
            view.writable_borrow_sources.remove(span);
        }
        view.writable_borrow_sources.extend(
            writable_borrow_sources
                .within(self.declaration)
                .map(|(span, ())| *span),
        );
    }
}

fn is_opaque_runtime_class(ty: &ResolvedType) -> bool {
    let ResolvedType::Class(class) = ty else {
        return false;
    };
    // Compiler-known identities cannot be redeclared, so the canonical name
    // identifies the runtime payload.
    class.arguments.is_empty()
        && [
            crate::compiler_known_stream::SOURCE_ID,
            crate::compiler_known_concurrency::SOURCE_ID,
        ]
        .into_iter()
        .any(|source| {
            crate::mir::RuntimeClassPayload::for_declaration(&class.name, source).is_some()
        })
}

/// The entries of a whole-program map that belong to one declaration, held
/// while that declaration's entries are those of a concrete instance. The
/// program's own entries come back before the next instance, so an instance
/// costs its own size.
struct InstanceFacts<K, V> {
    positions: crate::source::SpanIndex<K>,
    replaced: Vec<(K, V)>,
}

impl<K: Copy + Eq + std::hash::Hash, V: Clone> InstanceFacts<K, V> {
    fn new(entries: &HashMap<K, V>, position: impl Fn(&K, &V) -> Option<Span>) -> Self {
        Self {
            positions: crate::source::SpanIndex::new(
                entries
                    .iter()
                    .filter_map(|(key, value)| Some((position(key, value)?, *key))),
            ),
            replaced: Vec::new(),
        }
    }

    fn select(
        &mut self,
        entries: &mut HashMap<K, V>,
        declaration: Span,
        mut specialize: impl FnMut(&mut V),
    ) {
        entries.extend(self.replaced.drain(..));
        for (_, key) in self.positions.within(declaration) {
            if let Some(value) = entries.get_mut(key) {
                self.replaced.push((*key, value.clone()));
                specialize(value);
            }
        }
    }
}

pub(super) fn analyze(
    program: &Program,
    body_program: CallableBodyProgram<'_>,
    context: &OwnershipAnalysisContext<'_>,
    instances: &[SemanticCallableInstance],
    types: &TypeRegistry,
    checked: Option<ownership::CheckedTables>,
) -> (FactsByInstance, ownership::OwnershipAnalysis) {
    let mut functions = HashMap::default();
    for item in &program.items {
        match item {
            Item::Function(function) => {
                functions.insert(function.span, Cow::Borrowed(function));
            }
            Item::Class(class) => {
                for member in &class.members {
                    for callable in crate::property_hooks::member_callables(
                        member,
                        crate::property_hooks::PropertyHookContext::Class,
                    ) {
                        functions.insert(callable.span, callable);
                    }
                }
            }
            Item::Trait(declaration) => {
                for member in &declaration.members {
                    for callable in crate::property_hooks::member_callables(
                        member,
                        crate::property_hooks::PropertyHookContext::Trait,
                    ) {
                        functions.insert(callable.span, callable);
                    }
                }
            }
            _ => {}
        }
    }
    let mut facts = HashMap::default();
    let mut result = ownership::OwnershipAnalysis::default();
    if instances.is_empty() {
        return (facts, result);
    }
    let mut resolved_types = context.resolved_types.clone();
    let mut resolved_types_facts = InstanceFacts::new(&resolved_types, |span, _| Some(*span));
    let mut conversion_types = context.interface_conversion_types.clone();
    let mut conversion_types_facts = InstanceFacts::new(&conversion_types, |span, _| Some(*span));
    let mut calls = context.callable_value_calls.clone();
    let mut calls_facts = InstanceFacts::new(&calls, |span, _| Some(*span));
    let mut targets = context.call_targets.clone();
    let mut targets_facts = InstanceFacts::new(&targets, |span, _| Some(*span));
    let mut accessors = context.property_accessor_calls.clone();
    let mut accessors_facts = InstanceFacts::new(&accessors, |span, _| Some(*span));
    let mut algorithms = context.list_algorithm_calls.clone();
    let mut algorithms_facts = InstanceFacts::new(&algorithms, |span, _| Some(*span));
    let mut generic_calls = context.generic_call_specializations.clone();
    let mut generic_calls_facts = InstanceFacts::new(&generic_calls, |span, _| Some(*span));
    let mut closures = context.closures.clone();
    let mut closure_facts = InstanceFacts::new(&closures, |id, _| Some(id.span()));
    let mut bindings = context.binding_resolution.clone();
    let mut binding_facts =
        InstanceFacts::new(&bindings.declarations_by_id, |_, binding| binding.span);
    let mut return_borrows = context.return_borrows.clone();
    let mut previous_declaration = None;
    let mut instance_checker = ownership::InstanceChecker::new(program, context, checked);
    for instance in instances {
        let substitutions = instance
            .bindings
            .iter()
            .map(|(name, ty)| (name.clone(), types.resolved(*ty)))
            .collect::<HashMap<_, _>>();
        let copy = |ty: &ResolvedType| {
            !ownership::resolved_type_requires_conservative_move(ty)
                && !ownership::resolved_type_is_move_type(ty, context.move_enum_names)
        };
        let body = callable_contracts::BodyInstance::new(
            body_program,
            instance.declaration,
            substitutions.clone(),
            context.composition,
        );
        let declaration = body.declaration;
        if substitutions.is_empty() && declaration == instance.declaration {
            continue;
        }
        // A compiler-owned runtime payload (a file, readiness set, transfer
        // plan or group, cancellation source) is an opaque owned value with
        // no Doria-visible fields: exactly how the template already treats a
        // type parameter. Specializing for it changes no ownership fact, and
        // lookups fall back to the template's facts.
        if declaration == instance.declaration
            && substitutions.values().all(is_opaque_runtime_class)
        {
            continue;
        }
        let Some(function) = functions.get(&declaration) else {
            continue;
        };

        let substitute = |ty: &ResolvedType| body.substitute(ty);
        resolved_types_facts.select(&mut resolved_types, declaration, |ty| *ty = substitute(ty));
        conversion_types_facts.select(&mut conversion_types, declaration, |ty| {
            *ty = substitute(ty)
        });
        binding_facts.select(&mut bindings.declarations_by_id, declaration, |binding| {
            if let Some(ty) = &mut binding.source_type {
                *ty = substitute(ty);
            }
        });
        if let Some(previous) = previous_declaration.replace(declaration) {
            match context.return_borrows.get(&previous) {
                Some(borrow) => return_borrows.insert(previous, *borrow),
                None => return_borrows.remove(&previous),
            };
        }
        if let Some(borrow) = super::specialized_return_borrow(
            context.specialized_return_borrows,
            instance.declaration,
            &substitutions,
        ) {
            return_borrows.insert(declaration, borrow);
        } else if let Some(Some(borrow)) = return_borrows.get_mut(&declaration) {
            if borrow.kind == ReturnBorrowKind::Value {
                if let BorrowSource::Parameter(index) = borrow.source {
                    let source = function
                        .params
                        .get(index)
                        .and_then(|param| bindings.declaration_by_span.get(&param.span))
                        .and_then(|id| bindings.declarations_by_id.get(id))
                        .and_then(|binding| binding.source_type.as_ref());
                    if source.is_some_and(copy) {
                        return_borrows.insert(declaration, None);
                    }
                }
            }
        }
        closure_facts.select(&mut closures, declaration, |closure| {
            closure.function_type = substitute(&closure.function_type);
            closure.execution_function_type = substitute(&closure.execution_function_type);
            closure.inferred_return_type = substitute(&closure.inferred_return_type);
            for capture in &mut closure.captures {
                capture.source_type = substitute(&capture.source_type);
            }
            for effects in [
                &mut closure.inferred_checked_effects,
                &mut closure.required_checked_effects,
                &mut closure.ambient_checked_effects,
                &mut closure.test_assertion_checked_effects,
            ] {
                for effect in effects {
                    *effect = substitute(effect);
                }
            }
        });
        calls_facts.select(&mut calls, declaration, |call| {
            call.function_type = substitute(&call.function_type);
            call.return_type = substitute(&call.return_type);
            for effects in [
                &mut call.checked_effects,
                &mut call.required_checked_effects,
                &mut call.ambient_checked_effects,
                &mut call.test_assertion_checked_effects,
            ] {
                for effect in effects {
                    *effect = substitute(effect);
                }
            }
        });
        targets_facts.select(&mut targets, declaration, |target| {
            if let Some(specialized) = target.specialize(substitute) {
                *target = specialized;
            }
        });
        accessors_facts.select(&mut accessors, declaration, |calls| {
            for accessor in calls.getter.iter_mut().chain(calls.setter.iter_mut()) {
                accessor.declaring_type = substitute(&accessor.declaring_type);
                accessor.return_type = substitute(&accessor.return_type);
                if copy(&accessor.return_type)
                    && accessor
                        .return_borrow
                        .is_some_and(|borrow| borrow.kind == ReturnBorrowKind::Value)
                {
                    accessor.return_borrow = None;
                }
                if let Some(target) = accessor.target.specialize(substitute) {
                    accessor.target = target;
                }
                if let Some(parameter) = &mut accessor.parameter {
                    parameter.r#type = substitute(&parameter.r#type);
                }
                for effect in &mut accessor.checked_effects {
                    *effect = substitute(effect);
                }
            }
        });
        algorithms_facts.select(&mut algorithms, declaration, |call| {
            for ty in [
                &mut call.receiver_type,
                &mut call.element_type,
                &mut call.result_type,
                &mut call.callback_type,
            ] {
                *ty = substitute(ty);
            }
            if let Some(ty) = &mut call.accumulator_type {
                *ty = substitute(ty);
            }
            for effects in [
                &mut call.checked_effects,
                &mut call.required_checked_effects,
                &mut call.ambient_checked_effects,
                &mut call.test_assertion_checked_effects,
            ] {
                for effect in effects {
                    *effect = substitute(effect);
                }
            }
        });
        generic_calls_facts.select(&mut generic_calls, declaration, |call| {
            for GenericArgument::Type(ty) in &mut call.arguments {
                *ty = substitute(ty);
            }
        });
        // Authored identities are shared by different composing receivers. Each
        // body owns its local summaries; only callee summaries cross instances.
        let analysis = instance_checker.check(
            &OwnershipAnalysisContext {
                resolved_types: &resolved_types,
                interface_conversion_types: &conversion_types,
                binding_resolution: &bindings,
                return_borrows: &return_borrows,
                closures: &closures,
                callable_value_calls: &calls,
                call_targets: &targets,
                property_accessor_calls: &accessors,
                list_algorithm_calls: &algorithms,
                generic_call_specializations: &generic_calls,
                ..*context
            },
            declaration,
        );
        for diagnostic in analysis.diagnostics {
            if !result.diagnostics.contains(&diagnostic) {
                result.diagnostics.push(diagnostic);
            }
        }
        result
            .writeback_constraints
            .extend(analysis.writeback_constraints);
        let binding_facts = analysis
            .binding_ownership
            .into_iter()
            .filter(|(id, _)| {
                bindings.declarations_by_id.get(id).is_some_and(|binding| {
                    binding.span.is_some_and(|span| declaration.contains(span))
                })
            })
            .collect();
        facts.insert(
            Instance::new(instance.declaration, &substitutions),
            Arc::new(Facts {
                bindings: binding_facts,
                closures: analysis
                    .closures
                    .into_iter()
                    .filter(|(id, _)| declaration.contains(id.span()))
                    .collect(),
                retained_callables: analysis
                    .retained_callables
                    .into_iter()
                    .filter(|(span, _)| declaration.contains(*span))
                    .collect(),
                writable_borrow_sources: analysis
                    .writable_borrow_sources
                    .into_iter()
                    .filter(|span| declaration.contains(*span))
                    .collect(),
            }),
        );
    }
    (facts, result)
}

pub(super) fn composed_retained_summaries(
    program: &Program,
    body_program: CallableBodyProgram<'_>,
    context: &OwnershipAnalysisContext<'_>,
    types: &TypeRegistry,
) -> HashMap<Span, ownership::RetainedCallableInfo> {
    let mut instances = context
        .composition
        .callable_templates
        .keys()
        .map(|declaration| SemanticCallableInstance {
            declaration: *declaration,
            bindings: Vec::new(),
        })
        .collect::<Vec<_>>();
    instances.sort_by_key(|instance| instance.declaration);
    let (facts, _) = analyze(program, body_program, context, &instances, types, None);
    instances
        .into_iter()
        .filter_map(|instance| {
            let declaration =
                context.composition.callable_templates[&instance.declaration].declaration;
            facts
                .get(&Instance::new(instance.declaration, &HashMap::default()))
                .and_then(|facts| facts.retained_callables.get(&declaration))
                .cloned()
                .map(|summary| (instance.declaration, summary))
        })
        .collect()
}
