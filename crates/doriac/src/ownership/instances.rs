//! Checks concrete instances of generic callables against one whole-program
//! analysis.
//!
//! An instance differs from its template only inside its own declaration. A
//! callee's retained summary depends on the instance only when that callee can
//! call back into the declaration, so an instance analyzes its declaration and
//! the callables that are recursive with it. Everything else keeps the
//! program's summaries.

use super::*;

struct Callable<'a> {
    function: std::borrow::Cow<'a, ast::FunctionDecl>,
    owner: Option<&'a str>,
    type_params: &'a [ast::TypeParamDecl],
}

pub(crate) struct InstanceChecker<'a> {
    program: &'a ast::Program,
    /// Present between instances.
    tables: Option<Tables>,
    early_constructors: EarlyConstructors,
    callables: HashMap<Span, Callable<'a>>,
    components: HashMap<Span, std::rc::Rc<HashSet<Span>>>,
    closures: crate::source::SpanIndex<()>,
    /// Calls whose possible targets are known closures and functions.
    callback_calls: crate::source::SpanIndex<()>,
    whole_program: bool,
}

impl<'a> InstanceChecker<'a> {
    /// `checked` comes from checking the same program under `context`; without
    /// it the callables' summaries are inferred here.
    pub(crate) fn new(
        program: &'a ast::Program,
        context: &OwnershipAnalysisContext<'_>,
        checked: Option<CheckedTables>,
    ) -> Self {
        let CheckedTables(tables, early_constructors) = checked.unwrap_or_else(|| {
            let (tables, early_constructors) = build_tables(program, context);
            let mut checker = Checker::new(context, tables);
            checker.infer_retained_callables(program);
            checker.retained.findings.clear();
            CheckedTables(checker.into_tables(), early_constructors)
        });
        let mut callables = HashMap::default();
        for item in &program.items {
            if let Item::Function(function) = item {
                callables.insert(
                    function.span,
                    Callable {
                        function: std::borrow::Cow::Borrowed(function),
                        owner: None,
                        type_params: &[],
                    },
                );
            } else if let Some(owner) = member_owner(item) {
                for member in owner.members {
                    for function in crate::property_hooks::member_callables(member, owner.context) {
                        callables.insert(
                            function.span,
                            Callable {
                                function,
                                owner: Some(owner.name),
                                type_params: owner.type_params,
                            },
                        );
                    }
                }
            }
        }
        let mut components = HashMap::default();
        for component in retained::strongly_connected(&tables.retained.call_graph) {
            let component = std::rc::Rc::new(component);
            for member in component.iter() {
                components.insert(*member, component.clone());
            }
        }
        Self {
            program,
            tables: Some(tables),
            early_constructors,
            callables,
            components,
            closures: crate::source::SpanIndex::new(
                context
                    .closures
                    .keys()
                    .map(|id| (closure_position(*id), ())),
            ),
            callback_calls: crate::source::SpanIndex::new(
                context
                    .callback_capture_targets
                    .keys()
                    .map(|site| (*site, ())),
            ),
            // Composed trait bodies share authored identities between
            // receivers, so their instances still analyze the program.
            whole_program: !context.composition.callable_templates.is_empty(),
        }
    }

    /// Checks `declaration` under `context`, whose facts for it are those of
    /// one concrete instance.
    pub(crate) fn check(
        &mut self,
        context: &OwnershipAnalysisContext<'_>,
        declaration: Span,
    ) -> OwnershipAnalysis {
        let selected = self
            .callables
            .get(&declaration)
            .filter(|callable| !self.whole_program && callable.function.body.as_block().is_some());
        let Some(selected) = selected else {
            return check_in_whole_program(self.program, context, declaration);
        };
        let mut tables = self.tables.take().expect("instance tables were returned");

        // The declaration's own signature is the instance's.
        let (signature, retained_return) = callable_signature(
            &selected.function,
            selected.owner,
            selected.type_params,
            &SignatureFacts {
                context,
                classes: &tables.classes,
                move_nominal_names: &tables.move_nominal_names,
                early_constructors: &self.early_constructors,
                retained: &tables.retained,
            },
        );
        let borrow = match retained_return {
            Some(borrow) => Some(Some(borrow)),
            None => context.return_borrows.get(&declaration).copied(),
        };
        let previous_borrow = match borrow {
            Some(borrow) => tables.return_borrows.insert(declaration, borrow),
            None => tables.return_borrows.remove(&declaration),
        };
        let previous_signature = selected.replace_signature(&mut tables, signature);

        let mut checker = Checker::new(context, tables);
        let previous_calls = {
            let body = selected
                .function
                .body
                .as_block()
                .expect("selected a callable with a body");
            let calls = checker.retained_callees(body);
            checker.retained.call_graph.insert(declaration, calls)
        };
        let recursive = self.recursive_with(
            &checker.retained.call_graph,
            previous_calls.as_ref(),
            declaration,
        );
        let previous_recursion = checker.retained.recursive_calls.clone();
        checker
            .retained
            .recursive_calls
            .retain(|(caller, _)| !recursive.contains(caller));
        for (caller, callee) in recursive_edges(&checker.retained.call_graph, &recursive) {
            checker.retained.recursive_calls.insert((caller, callee));
        }

        let mut order = recursive.iter().copied().collect::<Vec<_>>();
        order.sort();
        let callables = order
            .iter()
            .filter_map(|span| self.callables.get(span))
            .filter(|callable| callable.function.body.as_block().is_some())
            .map(|callable| {
                (
                    std::borrow::Cow::Borrowed(callable.function.as_ref()),
                    callable.owner,
                )
            })
            .collect::<Vec<_>>();
        let within = |index: &crate::source::SpanIndex<()>| {
            callables
                .iter()
                .flat_map(|(function, _)| index.within(function.span))
                .map(|(span, ())| *span)
                .collect::<Vec<_>>()
        };
        let closures = within(&self.closures);
        let callback_calls = within(&self.callback_calls);
        // Known bodies, and the calls that join them, begin at the bottom of
        // the summary lattice.
        let mut summaries = Vec::new();
        for span in callables
            .iter()
            .map(|(function, _)| function.span)
            .chain(closures.iter().copied())
            .chain(callback_calls.iter().copied())
        {
            summaries.push((span, checker.retained.callables.remove(&span)));
        }
        let mut requirements = callback_calls;
        for span in &order {
            if checker.retained.implementations.contains_key(span) {
                requirements.push(*span);
                if !summaries.iter().any(|(known, _)| known == span) {
                    summaries.push((*span, checker.retained.callables.get(span).cloned()));
                }
            }
        }
        checker.converge_retained_callables(&callables, &requirements);
        checker.publish_function(&selected.function, selected.owner);
        checker.retained.findings.clear();

        let analysis = OwnershipAnalysis {
            diagnostics: std::mem::take(&mut checker.diagnostics),
            closures: std::mem::take(&mut checker.closure_ownership),
            binding_ownership: std::mem::take(&mut checker.binding_ownership),
            writable_borrow_sources: std::mem::take(&mut checker.writable_borrow_sources),
            retained_callables: summaries
                .iter()
                .filter(|(span, _)| declaration.contains(*span))
                .filter_map(|(span, _)| {
                    Some((*span, checker.retained.callables.get(span)?.clone()))
                })
                .collect(),
            writeback_constraints: std::mem::take(&mut checker.writeback.constraints),
            ..OwnershipAnalysis::default()
        };

        let mut tables = checker.into_tables();
        tables.retained.expression_values.clear();
        tables.retained.failed_storage_calls.clear();
        tables.retained.recursive_calls = previous_recursion;
        restore(&mut tables.retained.call_graph, declaration, previous_calls);
        for (span, summary) in summaries {
            tables.retained.callables.set(span, summary);
        }
        restore(&mut tables.return_borrows, declaration, previous_borrow);
        if let Some(previous) = previous_signature {
            selected.replace_signature(&mut tables, previous);
        }
        self.tables = Some(tables);
        #[cfg(test)]
        tests::assert_same_as_whole_program(self.program, context, declaration, &analysis);
        analysis
    }

    /// The declarations that `declaration` calls and that call it, under
    /// either its template's calls or this instance's.
    fn recursive_with(
        &self,
        graph: &HashMap<Span, HashSet<Span>>,
        template_calls: Option<&HashSet<Span>>,
        declaration: Span,
    ) -> HashSet<Span> {
        let mut recursive = self
            .components
            .get(&declaration)
            .map(|component| component.as_ref().clone())
            .unwrap_or_default();
        recursive.insert(declaration);
        // The template's own callees are in its component when they call back.
        // Only a callee this instance alone selects needs a search.
        for callee in graph.get(&declaration).into_iter().flatten() {
            let selected_by_template =
                template_calls.is_some_and(|template| template.contains(callee));
            if !selected_by_template && !recursive.contains(callee) {
                recursive.extend(path_members(graph, *callee, declaration));
            }
        }
        recursive
    }
}

/// Checks `declaration` with every summary inferred again under `context`.
fn check_in_whole_program(
    program: &ast::Program,
    context: &OwnershipAnalysisContext<'_>,
    declaration: Span,
) -> OwnershipAnalysis {
    let seed = context
        .retained_callable_seed
        .iter()
        .filter(|(span, _)| !declaration.contains(**span))
        .map(|(span, summary)| (*span, summary.clone()))
        .collect();
    check_callable_with_inferred_move_returns(
        program,
        &OwnershipAnalysisContext {
            retained_callable_seed: &seed,
            ..*context
        },
        declaration,
    )
}

impl Callable<'_> {
    /// Installs `signature` where the program's tables name this callable, and
    /// returns the one it replaces.
    fn replace_signature(&self, tables: &mut Tables, signature: Signature) -> Option<Signature> {
        let declaration = self.function.span;
        let known = |existing: &Signature| existing.declaration == Some(declaration);
        let Some(owner) = self.owner else {
            return tables
                .signatures
                .get_mut(&self.function.name)
                .filter(|existing| known(existing))
                .map(|existing| std::mem::replace(existing, signature));
        };
        if self.function.name == "__construct" {
            if let Some(existing) = tables.constructors.get_mut(owner).filter(|e| known(e)) {
                *existing = signature.clone();
            }
        }
        tables
            .methods
            .get_mut(&(owner.to_owned(), self.function.name.clone()))
            .filter(|existing| known(existing))
            .map(|existing| std::mem::replace(existing, signature))
    }
}

fn restore<V>(entries: &mut HashMap<Span, V>, key: Span, value: Option<V>) {
    match value {
        Some(value) => entries.insert(key, value),
        None => entries.remove(&key),
    };
}

fn reaches(graph: &HashMap<Span, HashSet<Span>>, from: Span, target: Span) -> bool {
    let mut pending = vec![from];
    let mut visited = HashSet::default();
    while let Some(next) = pending.pop() {
        if next == target {
            return true;
        }
        if visited.insert(next) {
            pending.extend(graph.get(&next).into_iter().flatten().copied());
        }
    }
    false
}

/// The declarations on some path from `from` to `target`.
fn path_members(graph: &HashMap<Span, HashSet<Span>>, from: Span, target: Span) -> HashSet<Span> {
    let mut pending = vec![from];
    let mut visited = HashSet::default();
    while let Some(next) = pending.pop() {
        if visited.insert(next) {
            pending.extend(graph.get(&next).into_iter().flatten().copied());
        }
    }
    visited
        .into_iter()
        .filter(|span| reaches(graph, *span, target))
        .collect()
}

fn recursive_edges(
    graph: &HashMap<Span, HashSet<Span>>,
    members: &HashSet<Span>,
) -> Vec<(Span, Span)> {
    members
        .iter()
        .flat_map(|caller| {
            graph
                .get(caller)
                .into_iter()
                .flatten()
                .map(|callee| (*caller, *callee))
        })
        .filter(|(caller, callee)| members.contains(callee) && reaches(graph, *callee, *caller))
        .collect()
}

fn closure_position(id: ClosureId) -> Span {
    Span {
        source: id.source,
        expansion: id.expansion,
        start: id.start,
        end: id.end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COMPARED: AtomicUsize = AtomicUsize::new(0);

    /// Every instance a unit test checks is also checked the long way.
    pub(super) fn assert_same_as_whole_program(
        program: &ast::Program,
        context: &OwnershipAnalysisContext<'_>,
        declaration: Span,
        found: &OwnershipAnalysis,
    ) {
        let expected = check_in_whole_program(program, context, declaration);
        let found = facts(found, context, declaration);
        let expected = facts(&expected, context, declaration);
        for (found, expected) in found.iter().zip(&expected) {
            let only = |values: &[String], other: &[String]| {
                let mut values = values.to_vec();
                values.retain(|value| !other.contains(value));
                values
            };
            assert_eq!(
                (only(found, expected), only(expected, found)),
                (Vec::new(), Vec::new()),
                "instance of {declaration:?}"
            );
        }
        COMPARED.fetch_add(1, Ordering::Relaxed);
    }

    fn facts(
        analysis: &OwnershipAnalysis,
        context: &OwnershipAnalysisContext<'_>,
        declaration: Span,
    ) -> Vec<Vec<String>> {
        fn sorted<T: std::fmt::Debug>(values: impl IntoIterator<Item = T>) -> Vec<String> {
            let mut values = values
                .into_iter()
                .map(|value| format!("{value:?}"))
                .collect::<Vec<_>>();
            values.sort();
            values
        }
        vec![
            sorted(&analysis.diagnostics),
            sorted(
                analysis
                    .closures
                    .iter()
                    .filter(|(id, _)| declaration.contains(closure_position(**id))),
            ),
            sorted(analysis.binding_ownership.iter().filter(|(id, _)| {
                context
                    .binding_resolution
                    .declarations_by_id
                    .get(id)
                    .and_then(|binding| binding.span)
                    .is_some_and(|span| declaration.contains(span))
            })),
            sorted(
                analysis
                    .writable_borrow_sources
                    .iter()
                    .filter(|span| declaration.contains(**span)),
            ),
            sorted(
                analysis
                    .retained_callables
                    .iter()
                    .filter(|(span, _)| declaration.contains(**span)),
            ),
            sorted(&analysis.writeback_constraints),
        ]
    }

    #[test]
    fn an_instance_has_the_facts_of_a_whole_program_check() {
        let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/native");
        for entry in std::fs::read_dir(examples).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "doria")
            {
                let source = std::fs::read_to_string(&path).unwrap();
                let _ = crate::check_source(path.display().to_string(), source);
            }
        }
        assert!(COMPARED.load(Ordering::Relaxed) > 100);
    }
}
