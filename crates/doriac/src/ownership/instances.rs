//! Checks concrete instances of generic callables against one whole-program
//! analysis.
//!
//! An instance differs from its template only inside its own declaration. A
//! callee's retained summary depends on the instance only when that callee can
//! call back into the declaration or call a closure the declaration contains,
//! so an instance analyzes its declaration and those callees. Everything else
//! keeps the program's summaries.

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
    callables: HashMap<Span, Callable<'a>>,
    components: HashMap<Span, std::rc::Rc<HashSet<Span>>>,
    /// The dependent callees of declarations with selected closures.
    with_closures: HashMap<Span, std::rc::Rc<HashSet<Span>>>,
    closures: crate::source::SpanIndex<()>,
    /// Closures that a call elsewhere can select.
    selected_closures: HashSet<Span>,
    /// Calls whose possible targets are known closures and functions.
    callback_calls: crate::source::SpanIndex<()>,
}

impl<'a> InstanceChecker<'a> {
    /// `checked` comes from checking the same program under `context`; without
    /// it the callables' summaries are inferred here.
    pub(crate) fn new(
        program: &'a ast::Program,
        context: &OwnershipAnalysisContext<'_>,
        checked: Option<CheckedTables>,
    ) -> Self {
        let CheckedTables(tables) = checked.unwrap_or_else(|| {
            let mut checker = Checker::new(context, build_tables(program, context));
            checker.infer_retained_callables(program);
            checker.retained.findings.clear();
            CheckedTables(checker.into_tables())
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
        let selected_closures = context
            .callback_capture_targets
            .values()
            .flatten()
            .map(|target| target.declaration)
            .collect();
        Self {
            program,
            selected_closures,
            tables: Some(tables),
            callables,
            components,
            with_closures: HashMap::default(),
            closures: crate::source::SpanIndex::new(
                context.closures.keys().map(|id| (id.span(), ())),
            ),
            callback_calls: crate::source::SpanIndex::new(
                context
                    .callback_capture_targets
                    .keys()
                    .map(|site| (*site, ())),
            ),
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
            .filter(|callable| callable.function.body.as_block().is_some());
        let Some(selected) = selected else {
            return check_in_whole_program(self.program, context, declaration);
        };
        let mut tables = self.tables.take().expect("instance tables were returned");

        // The declaration's own signature is the instance's.
        let signature = signature(
            &selected.function,
            &tables.classes,
            &tables.move_nominal_names,
            context.inferred_move_returns,
            context.return_borrows,
            selected.owner,
            selected.type_params,
        );
        let previous_borrow = match context.return_borrows.get(&declaration).copied() {
            Some(borrow) => Arc::make_mut(&mut tables.return_borrows).insert(declaration, borrow),
            None => Arc::make_mut(&mut tables.return_borrows).remove(&declaration),
        };
        let previous_signature = selected.replace_signature(&mut tables, signature);
        let origins = self.origins(declaration);
        let dependent = if origins.len() == 1 {
            self.components.get(&declaration).cloned()
        } else {
            let graph = &tables.retained.call_graph;
            let members = || std::rc::Rc::new(path_members(graph, declaration, &origins));
            let known = self.with_closures.entry(declaration);
            Some(known.or_insert_with(members).clone())
        };

        let mut checker = Checker::new(context, tables);
        let previous_calls = {
            let body = selected
                .function
                .body
                .as_block()
                .expect("selected a callable with a body");
            let calls = checker.retained_callees(body);
            checker
                .retained
                .facts_mut()
                .call_graph
                .insert(declaration, calls)
        };
        let dependent = self.with_selected_callees(
            dependent.as_deref().cloned().unwrap_or_default(),
            &origins,
            &checker.retained.call_graph,
            previous_calls.as_ref(),
            declaration,
        );
        let previous_recursion = checker.retained.recursive_calls.clone();
        checker
            .retained
            .facts_mut()
            .recursive_calls
            .retain(|(caller, _)| !dependent.contains(caller));
        for (caller, callee) in recursive_edges(&checker.retained.call_graph, &dependent) {
            checker
                .retained
                .facts_mut()
                .recursive_calls
                .insert((caller, callee));
        }

        let mut order = dependent.iter().copied().collect::<Vec<_>>();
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
        tables.retained.facts_mut().recursive_calls = previous_recursion;
        restore(
            &mut tables.retained.facts_mut().call_graph,
            declaration,
            previous_calls,
        );
        for (span, summary) in summaries {
            tables.retained.callables.set(span, summary);
        }
        restore(
            Arc::make_mut(&mut tables.return_borrows),
            declaration,
            previous_borrow,
        );
        if let Some(previous) = previous_signature {
            selected.replace_signature(&mut tables, previous);
        }
        self.tables = Some(tables);
        #[cfg(test)]
        tests::assert_same_as_whole_program(self.program, context, declaration, &analysis);
        analysis
    }

    /// What a callee must reach for its summary to depend on `declaration`:
    /// the declaration, or a closure inside it. A call reaches a closure
    /// without reaching the declaration that contains it.
    fn origins(&self, declaration: Span) -> HashSet<Span> {
        let closures = self.closures.within(declaration).map(|(span, ())| *span);
        closures
            .filter(|closure| self.selected_closures.contains(closure))
            .chain([declaration])
            .collect()
    }

    /// Adds `declaration` and the dependent callees that only this instance
    /// selects.
    fn with_selected_callees(
        &self,
        mut dependent: HashSet<Span>,
        origins: &HashSet<Span>,
        graph: &HashMap<Span, HashSet<Span>>,
        template_calls: Option<&HashSet<Span>>,
        declaration: Span,
    ) -> HashSet<Span> {
        dependent.insert(declaration);
        for callee in graph.get(&declaration).into_iter().flatten() {
            let selected_by_template =
                template_calls.is_some_and(|template| template.contains(callee));
            if !selected_by_template && !dependent.contains(callee) {
                dependent.extend(path_members(graph, *callee, origins));
            }
        }
        dependent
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
            return Arc::make_mut(&mut tables.signatures)
                .get_mut(&self.function.name)
                .filter(|existing| known(existing))
                .map(|existing| std::mem::replace(existing, signature));
        };
        if self.function.name == "__construct" {
            if let Some(existing) = Arc::make_mut(&mut tables.constructors)
                .get_mut(owner)
                .filter(|e| known(e))
            {
                *existing = signature.clone();
            }
        }
        Arc::make_mut(&mut tables.methods)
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

/// The declarations on some path from `from` to one of `targets`.
fn path_members(
    graph: &HashMap<Span, HashSet<Span>>,
    from: Span,
    targets: &HashSet<Span>,
) -> HashSet<Span> {
    let mut callers = HashMap::<Span, Vec<Span>>::default();
    let mut visited = HashSet::default();
    let mut pending = vec![from];
    while let Some(caller) = pending.pop() {
        if visited.insert(caller) {
            for callee in graph.get(&caller).into_iter().flatten() {
                callers.entry(*callee).or_default().push(caller);
                pending.push(*callee);
            }
        }
    }
    let mut members = HashSet::default();
    let mut pending = targets.intersection(&visited).copied().collect::<Vec<_>>();
    while let Some(member) = pending.pop() {
        if members.insert(member) {
            pending.extend(callers.get(&member).into_iter().flatten());
        }
    }
    members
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COMPARED: AtomicUsize = AtomicUsize::new(0);
    /// The compared instances of programs that compose traits.
    static COMPOSED: AtomicUsize = AtomicUsize::new(0);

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
        if !context.composition.callable_templates.is_empty() {
            COMPOSED.fetch_add(1, Ordering::Relaxed);
        }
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
                    .filter(|(id, _)| declaration.contains(id.span())),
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
        assert!(COMPOSED.load(Ordering::Relaxed) > 10);
    }

    /// A trait's body belongs to every class that composes it, each with its
    /// own type arguments.
    #[test]
    fn an_instance_of_a_composed_body_has_the_facts_of_a_whole_program_check() {
        let before = COMPOSED.load(Ordering::Relaxed);
        let source = "
            class Cursor { function __construct(borrow List<int> $source) {} }
            function apply<T>(function(take T): T $step, take T $value): T { return $step($value); }
            trait Passes<T> {
                function pass(take T $value): T {
                    return apply(function(take T $item): T { return $item; }, $value);
                }
                function down<U>(take U $value, int $depth): U {
                    if ($depth <= 0) { return $value; }
                    return $this->down($value, $depth - 1);
                }
            }
            trait Collects<T> {
                uses Passes<T>;
                function collect(take T $value): List<T> {
                    writable List<T> $all = [];
                    $all->add($this->pass($value));
                    return $all;
                }
            }
            class Numbers { uses Collects<int>; }
            class Cursors { uses Passes<Cursor>; }
            class Any<T> { uses Collects<T>; }
            function main(): void {
                let $values = [1];
                let $numbers = new Numbers();
                let $one = $numbers->collect(3);
                let $cursors = new Cursors();
                let $cursor = $cursors->pass(new Cursor($values));
                let $any = new Any<Cursor>();
                let $deep = $any->down($any->pass(new Cursor($values)), 2);
                let $words = new Any<string>();
                echo \"{$one[0]} {$cursor->source[0]} {$deep->source[0]} {$words->pass(\"a\")}\\n\";
            }
        ";
        let found = crate::check_source("composed.doria", source);
        assert!(found.is_ok(), "{found:?}");
        let compared = COMPOSED.load(Ordering::Relaxed) - before;
        assert!(compared >= 8, "compared {compared}");
    }

    /// Summaries of callees that call a closure of the instance follow that
    /// closure, whose sources differ between the template and the instance.
    #[test]
    fn a_callee_that_runs_an_instances_closure_has_the_instances_summary() {
        const TYPES: &str = "
            class Cursor { function __construct(borrow List<int> $source) {} }
            class Plain { function __construct(int $value) {} }
            function apply<T>(function(take T): T $step, take T $value): T { return $step($value); }
            function second<T>(function(take T): T $step, take T $value): T { return apply($step, $value); }
            function direct<T>(take T $value): T { return apply(fn(take T $item) => $item, $value); }
            function nested<T>(take T $value): T { return second(fn(take T $item) => $item, $value); }
            function push<T>(function(take T, writable List<T>): void $step, take T $value, writable List<T> $into): void {
                $step($value, $into);
            }
            function store<T>(take T $value, writable List<T> $into): void {
                push(function(take T $item, writable List<T> $items): void { $items->add($item); }, $value, $into);
            }
        ";
        let check = |body: &str| {
            let found = crate::check_source("instances.doria", format!("{TYPES}{body}"));
            found.err().map(|error| format!("{error:?}"))
        };
        for helper in ["direct", "nested"] {
            let kept = format!(
                "function main(): void {{
                    let $values = [1];
                    let $cursor = {helper}(new Cursor($values));
                    let $plain = {helper}(new Plain(2));
                    echo \"{{$cursor->source[0]}} {{$plain->value}}\\n\";
                }}"
            );
            assert_eq!(check(&kept), None);
            let escaped = format!(
                "function leak(): Cursor {{
                    let $values = [1];
                    return {helper}(new Cursor($values));
                }}
                function main(): void {{ let $cursor = leak(); }}"
            );
            let error = check(&escaped).expect("the cursor outlives its source");
            assert!(error.contains("E0762"), "{error}");
        }
        let stored = "function main(): void {
            let $values = [1];
            writable List<Cursor> $cursors = [];
            writable List<Plain> $plains = [];
            store(new Cursor($values), $cursors);
            store(new Plain(2), $plains);
        }";
        assert_eq!(check(stored), None);
    }
}
