//! Checks independent bodies side by side.
//!
//! Collecting declarations settles every fact a body may read about another
//! one: signatures, class members, conditions. Each function, class, trait or
//! constant is then checked from those facts alone, by a checker that keeps
//! what it finds to itself. The findings join in source order. A result
//! therefore never depends on the number of workers or on their timing, and
//! messages and numbers are those of one checker that works in source order.

use super::*;
use crate::numbering::{numbered, unnumbered, Numbered, Renumbering};
use std::hash::Hash;

/// Which numbers one body's findings use.
struct Numbers {
    types: Vec<TypeKind>,
    bindings: usize,
    enum_instances: HashMap<EnumType<TypeId>, EnumDefinition>,
}

/// What one worker's bodies found for one table, one body after another.
struct Column<T> {
    /// Each body that found anything, and how much.
    bodies: Vec<(usize, usize)>,
    facts: Vec<T>,
}

impl<T> Default for Column<T> {
    fn default() -> Self {
        Self {
            bodies: Vec::new(),
            facts: Vec::new(),
        }
    }
}

impl<T> Column<T> {
    fn keep(&mut self, body: usize, find: impl FnOnce(&mut Vec<T>)) {
        let before = self.facts.len();
        find(&mut self.facts);
        if self.facts.len() > before {
            self.bodies.push((body, self.facts.len() - before));
        }
    }
}

/// What all bodies found for one table, by worker.
struct Columns<T>(Vec<Column<T>>);

impl<T> Default for Columns<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Columns<T> {
    fn add(&mut self, column: Column<T>) {
        self.0.push(column);
    }

    fn len(&self) -> usize {
        self.0.iter().map(|column| column.facts.len()).sum()
    }

    /// Hands over every fact in the order of the bodies.
    fn for_each(self, mut join: impl FnMut(usize, T)) {
        let mut order = Vec::new();
        let mut facts = Vec::new();
        for (worker, column) in self.0.into_iter().enumerate() {
            order.extend(
                column
                    .bodies
                    .into_iter()
                    .map(|(body, count)| (body, worker, count)),
            );
            facts.push(column.facts.into_iter());
        }
        order.sort_unstable();
        for (body, worker, count) in order {
            for fact in facts[worker].by_ref().take(count) {
                join(body, fact);
            }
        }
    }

    /// The same, with the numbers that the facts have among all bodies.
    fn for_each_renumbered(self, numbers: &[Renumbering], mut join: impl FnMut(T))
    where
        T: Numbered,
    {
        self.for_each(|body, mut fact| {
            if !numbers[body].is_identity() {
                fact.renumber(&numbers[body]);
            }
            join(fact);
        });
    }
}

/// Facts about the body itself replace what was known about it.
fn replace<K: Numbered + Eq + Hash, V: Numbered>(
    table: &mut Table<K, V>,
    found: Columns<(K, V)>,
    numbers: &[Renumbering],
) {
    let table = table.owned_mut();
    table.reserve(found.len());
    found.for_each_renumbered(numbers, |(key, value)| {
        table.insert(key, value);
    });
}

/// Several bodies add to one entry.
fn unite<K: Numbered + Eq + Hash, V: Numbered + Eq + Hash>(
    table: &mut Table<K, HashSet<V>>,
    found: Columns<(K, HashSet<V>)>,
    numbers: &[Renumbering],
) {
    let table = table.owned_mut();
    found.for_each_renumbered(numbers, |(key, values)| {
        table.entry(key).or_default().extend(values);
    });
}

/// Every body that needs the entry works out the same one.
fn remember<K: Numbered + Eq + Hash, V: Numbered>(
    table: &mut Table<K, V>,
    found: Columns<(K, V)>,
    numbers: &[Renumbering],
) {
    let table = table.owned_mut();
    found.for_each_renumbered(numbers, |(key, value)| {
        table.entry(key).or_insert(value);
    });
}

/// Every field of [`Checker`] stands in one of these lists, and `share` does
/// not compile without all of them.
macro_rules! fields {
    ($apply:ident) => {
        $apply! {
            // What each body records about itself.
            replaced: assertions, assertion_completions, symbolic_classes, constrained_receivers,
                class_member_lookups, functions, function_signatures, integer_expression_types,
                float_expression_types, expression_types, shared_construction_types,
                collection_construction_types, mixed_box_plans, enum_case_values,
                enum_case_constructions, type_test_types, matches, whens, constant_conditions,
                given_preludes, call_targets, method_call_targets, static_member_targets,
                static_receiver_types, generic_call_specializations, core_operation_calls,
                pending_generic_calls, stated_type_arguments, pending_enum_constructions,
                pending_availability_calls, declared_conformance_types, method_receiver_types,
                integer_literals, negative_integer_literals, parameter_defaults, override_roots,
                overridden_declarations, constructor_parameters, foreach_loops,
                contextual_expression_types, callback_patterns, effect_site_sources,
                unscoped_automatic_effects, class_initializer_effects,
                callable_observed_checked_effects, callable_observed_reach_effects,
                closure_reach_effects, callable_declared_checked_effects, callable_dependencies,
                closure_dependencies, open_function_value_calls,
                callable_effective_checked_effects, throw_error_types, try_uncovered_effects,
                catch_error_types, function_types_by_span, binding_ids, closures, closure_types,
                callable_value_calls, function_conversions, assertion_callable_invocations, list_algorithm_calls,
                property_writes, property_accessor_calls, member_receiver_access;
            united: callable_coherence_obligations, nominal_instantiation_templates,
                callable_nominal_instantiation_templates;
            remembered: interface_requirements, declared_class_conformance_cache,
                nominal_instantiation_parents;
            sets: dead_branches, mixed_literals, constrained_display_calls, display_conversion_sites,
                class_instantiations, enum_instantiations, negated_integer_literal_operands,
                exact_method_calls, writable_object_paths,
                contract_member_references, traits_with_invalid_bodies;
            logs: diagnostics, reach_sites, symbolic_collection_keys,
                pending_relational_comparisons, pending_condition_type_checks,
                pending_class_conformance_checks;
            // Facts by position that only the body itself reads.
            own: checked_effect_sites, catch_coverage;
            // What a body reads and never changes.
            fixed: nominal_items, source_texts, compilation_context, compilation_contexts,
                source_semantic_contexts, global_symbols, test_semantics, classes, contracts,
                composition, interface_definitions, enums, callable_instances,
                generic_call_graph, const_evaluation, ambient_effect_seed, ambient_reach_seed,
                specialized_return_borrow_seed, retained_source_seed, attributes;
            seeds: callback_ambient_effect_seed, return_borrow_seed, retained_callable_seed,
                generated_test_effect_seed;
            // Where the check of a body stands. Nothing is open between bodies.
            open: type_parameter_scopes, nominal_condition_scopes, formed_types,
                checking_type_constraints, instantiation_declaration, instantiation_condition,
                current_callable, when_contexts, finalizer_boundaries, effect_scopes, inferred,
                active_closures, initializing_bindings, nominal_identity_depth,
                contract_type_depth, active_loop_depth, allow_terminal_assertion;
        }
    };
}

/// Joins what bodies found for a table, unless that is nothing.
macro_rules! join {
    ($joins:expr, $columns:expr, |$found:ident| $join:expr) => {
        let $found = $columns;
        if $found.len() > 0 {
            $joins.push(($found.len(), Box::new(move || $join)));
        }
    };
}

macro_rules! share {
    (
        replaced: $($replaced:ident),*; united: $($united:ident),*;
        remembered: $($remembered:ident),*; sets: $($set:ident),*; logs: $($log:ident),*;
        own: $($own:ident),*; fixed: $($fixed:ident),*; seeds: $($seed:ident),*;
        open: $($open:ident),*;
    ) => {
        /// What bodies found for each table: a [`Column`] from one worker, or
        /// the [`Columns`] of all.
        #[allow(non_camel_case_types)]
        #[derive(Default)]
        struct Found<
            $($replaced,)* $($united,)* $($remembered,)* $($set,)* $($log,)* $($own,)*
            foreign, effect_regions, binding_resolution,
        > {
            $($replaced: $replaced,)*
            $($united: $united,)*
            $($remembered: $remembered,)*
            $($set: $set,)*
            $($log: $log,)*
            $($own: $own,)*
            foreign: foreign,
            effect_regions: effect_regions,
            binding_resolution: binding_resolution,
        }

        impl<'program> Checker<'program> {
            /// Makes every fact read-only, for the checkers of bodies to share.
            fn settle(&mut self) {
                $(self.$replaced.settle();)*
                $(self.$united.settle();)*
                $(self.$remembered.settle();)*
                $(self.$set.settle();)*
                $(self.$log.settle();)*
                $(self.$seed.settle();)*
                self.enum_instances.settle();
                self.types.settle();
                self.foreign.settle();
            }

            /// Owns the facts again, once no body is being checked.
            fn unsettle(&mut self) {
                $(self.$replaced.unsettle();)*
                $(self.$united.unsettle();)*
                $(self.$remembered.unsettle();)*
                $(self.$set.unsettle();)*
                $(self.$log.unsettle();)*
                $(self.$seed.unsettle();)*
                self.enum_instances.unsettle();
                self.types.unsettle();
                self.foreign.unsettle();
            }

            /// A checker for one body after another, from the settled facts.
            fn share(&self) -> Self {
                Self {
                    program: self.program,
                    callable_body_program: self.callable_body_program,
                    flow_facts: self.flow_facts.clone(),
                    discovers_contracts: self.discovers_contracts,
                    uncalled_entrypoint: self.uncalled_entrypoint,
                    enum_metadata_dirty: false,
                    next_binding_id: self.next_binding_id,
                    current_lexical_owner: LexicalOwner::TopLevel,
                    enum_instances: self.enum_instances.share(),
                    types: self.types.share(),
                    foreign: self.foreign.share(),
                    effect_regions: Default::default(),
                    binding_resolution: Default::default(),
                    $($replaced: self.$replaced.share(),)*
                    $($united: self.$united.share(),)*
                    $($remembered: self.$remembered.share(),)*
                    $($set: self.$set.share(),)*
                    $($log: self.$log.share(),)*
                    $($own: Default::default(),)*
                    $($fixed: self.$fixed.share(),)*
                    $($seed: self.$seed.share(),)*
                    $($open: Default::default(),)*
                }
            }

            /// Checks what the program's items declare, side by side where
            /// that saves time. Keeps nothing and answers `false` when a body
            /// calls [`Checker::uncalled_entrypoint`].
            pub(super) fn check_item_bodies(
                &mut self,
                items: &'program crate::ast::Items,
            ) -> bool {
                self.settle();
                let settled = (self.types.count(), self.next_binding_id);
                let workers = crate::parallel::body_workers(items.iter().map(body_count).sum());
                let mut checkers = (0..workers)
                    .map(|_| (self.share(), Found::default()))
                    .collect::<Vec<_>>();
                let numbers = crate::parallel::map_with(
                    &mut checkers,
                    items.len(),
                    |(checker, found), body| {
                        checker.check_item_body(&items[body]);
                        $(checker.$open = Default::default();)*
                        $(Column::keep(&mut found.$replaced, body, |facts| checker.$replaced.drain_found(facts));)*
                        $(Column::keep(&mut found.$united, body, |facts| checker.$united.drain_found(facts));)*
                        $(Column::keep(&mut found.$remembered, body, |facts| checker.$remembered.drain_found(facts));)*
                        $(Column::keep(&mut found.$set, body, |facts| checker.$set.drain_found(facts));)*
                        $(Column::keep(&mut found.$log, body, |facts| checker.$log.drain_found(facts));)*
                        $(Column::keep(&mut found.$own, body, |facts| {
                            facts.extend(std::mem::take(&mut checker.$own));
                        });)*
                        Column::keep(&mut found.foreign, body, |facts| facts.push(checker.foreign.take_found()));
                        Column::keep(&mut found.effect_regions, body, |facts| {
                            facts.push(std::mem::take(&mut checker.effect_regions));
                        });
                        Column::keep(&mut found.binding_resolution, body, |facts| {
                            facts.push(std::mem::take(&mut checker.binding_resolution));
                        });
                        let bindings = checker.next_binding_id - settled.1;
                        checker.next_binding_id = settled.1;
                        Numbers {
                            types: checker.types.take_found(),
                            bindings,
                            enum_instances: checker.enum_instances.take_found(),
                        }
                    },
                );
                let entrypoint = self.uncalled_entrypoint;
                let called = |checker: &Self| checker.uncalled_entrypoint != entrypoint;
                if checkers.iter().any(|(checker, _)| called(checker)) {
                    drop(checkers);
                    self.unsettle();
                    return false;
                }
                let mut found = Found::default();
                for (_, part) in checkers {
                    $(Columns::add(&mut found.$replaced, part.$replaced);)*
                    $(Columns::add(&mut found.$united, part.$united);)*
                    $(Columns::add(&mut found.$remembered, part.$remembered);)*
                    $(Columns::add(&mut found.$set, part.$set);)*
                    $(Columns::add(&mut found.$log, part.$log);)*
                    $(Columns::add(&mut found.$own, part.$own);)*
                    Columns::add(&mut found.foreign, part.foreign);
                    Columns::add(&mut found.effect_regions, part.effect_regions);
                    Columns::add(&mut found.binding_resolution, part.binding_resolution);
                }
                self.unsettle();
                let numbers = numbers
                    .into_iter()
                    .map(|numbers| self.join_numbers(settled, numbers))
                    .collect::<Vec<_>>();
                let numbers = &numbers;

                // Every table has its own facts, so they join side by side too.
                let Self {
                    $($replaced,)* $($united,)* $($remembered,)* $($set,)* $($log,)* $($own,)*
                    foreign, effect_regions, binding_resolution, ..
                } = self;
                let mut joins = Vec::<(usize, crate::parallel::Job<'_>)>::new();
                $(join!(joins, found.$replaced, |columns| {
                    replace($replaced, columns, numbers)
                });)*
                $(join!(joins, found.$united, |columns| {
                    unite($united, columns, numbers)
                });)*
                $(join!(joins, found.$remembered, |columns| {
                    remember($remembered, columns, numbers)
                });)*
                $(join!(joins, found.$set, |columns| {
                    columns.for_each_renumbered(numbers, |key| {
                        $set.insert(key);
                    });
                });)*
                $(join!(joins, found.$log, |columns| {
                    columns.for_each_renumbered(numbers, |value| $log.push(value));
                });)*
                $(join!(joins, found.$own, |columns| {
                    columns.for_each(|_, (key, value)| {
                        $own.insert(key, value);
                    });
                });)*
                join!(joins, found.foreign, |columns| {
                    columns.for_each(|body, found| foreign.join(found, &numbers[body]));
                });
                join!(joins, found.effect_regions, |columns| {
                    columns.for_each(|_, found| effect_regions.join(found));
                });
                let columns = found.binding_resolution;
                let bindings: crate::parallel::Job<'_> = Box::new(move || {
                    columns.for_each(|body, found| binding_resolution.join(found, &numbers[body]));
                });
                // The one that takes longest should not start last.
                joins.sort_by_key(|(facts, _)| std::cmp::Reverse(*facts));
                let tables = joins.into_iter().map(|(_, join)| join);
                let joins = std::iter::once(bindings).chain(tables).collect();
                crate::parallel::run_all(workers, joins);
                true
            }
        }
    };
}
fields!(share);

// These hold resolved types, which stand for themselves, and no numbers.
unnumbered!(
    AssertionCompletionInfo,
    AssertionSemanticInfo,
    CallableTarget,
    CallableValueCallInfo,
    ConstructorParameterSemanticInfo,
    CoreValueCallInfo,
    FunctionTypeSemanticInfo,
    GenericSpecialization,
    ListAlgorithmCallInfo,
    MatchSemanticInfo,
    MethodCallSemanticInfo,
    MixedBoxPlan,
    ObjectPathAccess,
    OpenFunctionValueCall,
    PropertyAccessorCalls,
    PropertyWriteSemanticInfo,
    WhenSemanticInfo,
    call_type_arguments::StatedTypeArguments,
    callable_contracts::EffectDependency,
    executable_effects::Members,
    executable_effects::SiteSource,
    reachability::ReachTarget,
);

numbered! {
    CaptureSemanticInfo {
        source_binding_id, environment_binding_id;
        mode, declaration_span, first_use_span, use_spans, source_type, required_capability,
    }
    CheckedEffectSet { ordered, reach, seed, members }
    ClosureSemanticInfo {
        captures;
        closure_id, function_type, execution_function_type, inferred_invocation_mode,
        inferred_checked_effects, required_checked_effects, ambient_checked_effects,
        test_assertion_checked_effects, inferred_return_type, execution_boundary_span,
    }
    ForeachSemanticInfo {
        binding_ids;
        iterable_span, iterable_type, iterable_family, iteration_kind, first_binding_type,
        value_binding_type, first_binding_type_span, value_binding_type_span, first_binding_span,
        value_binding_span, value_access, iteration_order, source, package,
    }
    GenericInference { bindings, return_ty; callee, type_params }
    PendingGenericCall { inference; declaration }
    EnumDefinition {
        source_type, cases;
        id, name, type_params, backing_type, case_by_name, capabilities, layout, span, name_span,
    }
    EnumCaseDefinition { payload; id, name, span, name_span, tag, backing_value }
    EnumPayloadDefinition { ty; name, span }
}

impl<'program> Checker<'program> {
    /// Runs `check` on a checker of its own and drops everything it finds but
    /// the answer.
    pub(super) fn trial<T>(&mut self, check: impl FnOnce(&mut Self) -> T) -> T {
        self.settle();
        let mut checker = self.share();
        let answer = check(&mut checker);
        drop(checker);
        self.unsettle();
        answer
    }

    pub(super) fn check_item_body(&mut self, item: &'program Item) {
        match item {
            Item::Function(function) => self.check_function(function, None),
            Item::Constant(constant) => self.check_constant_initializer(constant, None),
            Item::Class(class_decl) => self.check_class(class_decl),
            Item::Enum(enum_decl) => self.check_enum(enum_decl),
            Item::Trait(declaration) => self.check_trait_bodies(declaration),
            Item::Interface(_)
            | Item::ExternBlock(_)
            | Item::ForeignAggregate(_)
            | Item::Statement(_) => {}
        }
    }

    fn join_numbers(
        &mut self,
        (settled_types, settled_bindings): (usize, usize),
        found: Numbers,
    ) -> Renumbering {
        let numbers = Renumbering {
            types: self.types.join(settled_types, found.types),
            settled_bindings,
            found_bindings: found.bindings,
            first_binding: self.next_binding_id,
        };
        self.next_binding_id += found.bindings;
        let mut enum_instances = found.enum_instances.into_iter().collect::<Vec<_>>();
        enum_instances.sort_unstable_by_key(|(_, definition)| definition.id);
        for (mut enumeration, mut definition) in enum_instances {
            enumeration.renumber(&numbers);
            if !self.enum_instances.contains_key(&enumeration) {
                definition.renumber(&numbers);
                definition.set_id(EnumId(self.enum_instances.len()));
                self.enum_instances.insert(enumeration, definition);
                self.enum_metadata_dirty = true;
            }
        }
        numbers
    }
}

/// How many bodies an item holds, to judge how much work it is.
fn body_count(item: &Item) -> usize {
    match item {
        Item::Function(_) => 1,
        Item::Class(class) => class.members.len(),
        Item::Trait(declaration) => declaration.members.len(),
        _ => 0,
    }
}
