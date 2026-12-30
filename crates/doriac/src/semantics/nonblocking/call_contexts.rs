//! Instantiate callback provenance at call sites. Formal parameters and returned
//! closures must not join unrelated callers; stored properties remain shared facts.
//!
//! Only a callable value can carry provenance across a call, so a call gets a
//! context of its own caller only when a callable can cross it: through a
//! parameter, the result, a callback invocation, or a closure environment. Any
//! other call shares one context per callee and specialization. Keying every
//! call by its caller instead would give each call path through the program a
//! context of its own, which grows exponentially with call depth.

use super::relevance::{blocking_bodies, callable_bodies, declared_body};
use super::*;
use crate::semantics::callable_contracts::BodyInstance;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ScopedValue(Option<usize>, Value);

/// The value flows between scoped values, with each value's successors and
/// predecessors, so propagation follows a value's own edges instead of
/// rescanning every edge.
#[derive(Default)]
struct Flows {
    edges: HashSet<(ScopedValue, ScopedValue)>,
    successors: HashMap<ScopedValue, Vec<ScopedValue>>,
    predecessors: HashMap<ScopedValue, Vec<ScopedValue>>,
}

impl Flows {
    fn insert(&mut self, (source, target): (ScopedValue, ScopedValue)) -> bool {
        if !self.edges.insert((source, target)) {
            return false;
        }
        self.successors.entry(source).or_default().push(target);
        self.predecessors.entry(target).or_default().push(source);
        true
    }

    fn len(&self) -> usize {
        self.edges.len()
    }

    fn successors(&self, value: ScopedValue) -> &[ScopedValue] {
        self.successors.get(&value).map_or(&[], Vec::as_slice)
    }

    fn predecessors(&self, value: ScopedValue) -> &[ScopedValue] {
        self.predecessors.get(&value).map_or(&[], Vec::as_slice)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Origin {
    body: Span,
    environment: usize,
}

struct Context {
    body: Span,
    effective: Span,
    parent: Option<usize>,
    entry: Option<Span>,
    environment: Option<usize>,
    blocking: Option<Span>,
    instance: BodyInstance,
}

#[derive(PartialEq, Eq, Hash)]
struct Instance {
    /// The caller context and call site, for a call a callable can cross.
    caller: Option<(usize, Span)>,
    body: Span,
    environment: Option<usize>,
    bindings: Vec<(String, ResolvedType)>,
}

/// The graph's facts by the body they belong to, so a context takes its own
/// body's facts without a look at every other one.
#[derive(Default)]
struct BodyFacts<'a> {
    by_body: HashMap<Span, Facts<'a>>,
    /// Flows between values no body owns.
    shared_flows: Vec<(Value, Value)>,
}

/// A value, and the body it belongs to.
type Owned = (Value, Option<Span>);

#[derive(Default)]
struct Facts<'a> {
    flows: Vec<(Owned, Owned)>,
    packed_fields: Vec<(Owned, Owned, &'a StoredField)>,
    unpacked_fields: Vec<(Owned, Owned, &'a StoredField)>,
    /// The closures written in the body.
    closures: Vec<Span>,
    cleanups: Vec<(Span, Value)>,
    generic_cleanups: Vec<(Span, &'a ResolvedType, Value)>,
    calls: Vec<&'a Call>,
}

impl<'a> Facts<'a> {
    fn extend(&mut self, other: Self) {
        self.flows.extend(other.flows);
        self.packed_fields.extend(other.packed_fields);
        self.unpacked_fields.extend(other.unpacked_fields);
        self.closures.extend(other.closures);
        self.cleanups.extend(other.cleanups);
        self.generic_cleanups.extend(other.generic_cleanups);
        self.calls.extend(other.calls);
    }
}

impl<'a> BodyFacts<'a> {
    /// Takes the facts of `bodies`.
    fn new(checker: &Checker<'_>, graph: &'a Graph, bodies: &Bodies) -> Self {
        let mut workers = vec![(); crate::parallel::body_workers(graph.parts.len())];
        let parts = crate::parallel::map_with(&mut workers, graph.parts.len(), |(), index| {
            Self::of_part(checker, graph, &graph.parts[index], bodies)
        });
        let mut facts = Self::default();
        for part in parts {
            facts.shared_flows.extend(part.shared_flows);
            for (body, found) in part.by_body {
                facts.of(body).extend(found);
            }
        }
        for (body, site, value) in &graph.cleanups {
            facts.of(*body).cleanups.push((*site, *value));
        }
        for (body, site, ty, value) in &graph.generic_cleanups {
            facts.of(*body).generic_cleanups.push((*site, ty, *value));
        }
        facts
    }

    fn of_part(checker: &Checker<'_>, graph: &Graph, part: &'a Part, bodies: &Bodies) -> Self {
        let mut facts = Self::default();
        let owned = |value: Value| (value, graph.owner(checker, value));
        // Whether a fact is kept, and in which body, if any.
        let kept_in = |source: Owned, target: Owned| {
            let body = source.1.or(target.1);
            (!body.is_some_and(|body| !bodies.contain(body))).then_some(body)
        };
        for (source, target) in &part.flows {
            let (source, target) = (owned(*source), owned(*target));
            match kept_in(source, target) {
                Some(Some(body)) => facts.of(body).flows.push((source, target)),
                Some(None) => facts.shared_flows.push((source.0, target.0)),
                None => {}
            }
        }
        for (source, target, field) in &part.packed_fields {
            let (source, target) = (owned(*source), owned(*target));
            if let Some(Some(body)) = kept_in(source, target) {
                facts.of(body).packed_fields.push((source, target, field));
            }
        }
        for (source, target, field) in &part.unpacked_fields {
            let (source, target) = (owned(*source), owned(*target));
            if let Some(Some(body)) = kept_in(source, target) {
                facts.of(body).unpacked_fields.push((source, target, field));
            }
        }
        for closure in &part.closures {
            if let (_, Some(body)) = owned(Value::Expression(*closure)) {
                if bodies.contain(body) {
                    facts.of(body).closures.push(*closure);
                }
            }
        }
        for call in &part.calls {
            if bodies.contain(call.owner) {
                facts.of(call.owner).calls.push(call);
            }
        }
        facts
    }

    fn of(&mut self, body: Span) -> &mut Facts<'a> {
        self.by_body.entry(body).or_default()
    }
}

/// The bodies that a question is about.
enum Bodies {
    All,
    Only(HashSet<Span>),
}

impl Bodies {
    fn contain(&self, body: Span) -> bool {
        match self {
            Self::All => true,
            Self::Only(bodies) => bodies.contains(&body),
        }
    }
}

struct Solver<'a, 'program> {
    checker: &'a Checker<'program>,
    graph: &'a Graph,
    /// The other bodies cannot change the answer.
    bodies: &'a Bodies,
    facts: BodyFacts<'a>,
    contexts: Vec<Context>,
    /// The callables that have a context.
    effective_bodies: HashSet<Span>,
    instances: HashMap<Instance, usize>,
    flows: Flows,
    origins: HashMap<ScopedValue, HashSet<Origin>>,
    unknown: HashSet<ScopedValue>,
    /// Caller context, callee context, and the call site in the caller.
    edges: HashSet<(usize, usize, Span)>,
    cleanups: HashSet<(usize, usize, Span, Value)>,
    packed_fields: HashSet<(ScopedValue, ScopedValue, &'a StoredField)>,
    unpacked_fields: HashSet<(ScopedValue, ScopedValue, &'a StoredField)>,
    roots: Roots,
    specializations: Option<cleanup_effects::Specializations>,
    /// How many contexts have had each of their calls resolved.
    resolved: usize,
    /// The calls of a callable value, with the caller context, in the order
    /// their contexts were made. A call is resolved again for each callable
    /// that reaches it later.
    callback_calls: Vec<(usize, &'a Call)>,
    /// By position in `callback_calls`.
    resolved_callbacks: HashSet<(usize, Origin)>,
}

#[derive(Clone, Copy)]
enum Roots {
    Executable,
    AuthoredContract,
}

/// What the callable values of a program hold.
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Callbacks {
    pub known_callback_targets: HashMap<Span, Vec<Span>>,
    pub callback_captures: HashMap<Span, Vec<crate::ownership::CallbackCaptureTarget>>,
    pub callback_values: HashMap<Span, Vec<crate::ownership::CallbackCaptureTarget>>,
}

/// The callables that executed calls and arguments hold.
pub(super) fn callbacks(checker: &Checker<'_>, graph: &Graph) -> Callbacks {
    callbacks_from(checker, graph, Roots::Executable)
}

/// The same from the declared contracts, whatever the program calls.
pub(super) fn contract_callbacks(checker: &Checker<'_>, graph: &Graph) -> Callbacks {
    callbacks_from(checker, graph, Roots::AuthoredContract)
}

fn callbacks_from(checker: &Checker<'_>, graph: &Graph, roots: Roots) -> Callbacks {
    let bodies = Bodies::Only(callable_bodies(checker, graph));
    let callbacks = Solver::solve(checker, graph, roots, &bodies).callbacks();
    #[cfg(any(test, debug_assertions))]
    assert_eq!(
        callbacks,
        Solver::solve(checker, graph, roots, &Bodies::All).callbacks(),
        "a body that was left out decides what a callable value holds",
    );
    callbacks
}

/// The first site that may block in each of `asked` that has one.
pub(super) fn blockers(
    checker: &Checker<'_>,
    graph: &Graph,
    asked: &HashSet<Span>,
) -> HashMap<Span, Span> {
    let bodies = blocking_bodies(checker, graph, asked).map_or(Bodies::All, Bodies::Only);
    let mut blockers = blockers_in(checker, graph, &bodies);
    blockers.retain(|body, _| asked.contains(body));
    #[cfg(any(test, debug_assertions))]
    {
        let mut all = blockers_in(checker, graph, &Bodies::All);
        all.retain(|body, _| asked.contains(body));
        assert_eq!(blockers, all, "a body that was left out may block");
    }
    blockers
}

fn blockers_in(checker: &Checker<'_>, graph: &Graph, bodies: &Bodies) -> HashMap<Span, Span> {
    let mut blockers = HashMap::default();
    for roots in [Roots::Executable, Roots::AuthoredContract] {
        blockers.extend(Solver::solve(checker, graph, roots, bodies).blockers());
    }
    blockers
}

impl<'a, 'program> Solver<'a, 'program> {
    fn solve(
        checker: &'a Checker<'program>,
        graph: &'a Graph,
        roots: Roots,
        bodies: &'a Bodies,
    ) -> Self {
        let mut solver = Solver {
            checker,
            graph,
            facts: BodyFacts::new(checker, graph, bodies),
            bodies,
            contexts: Vec::new(),
            effective_bodies: HashSet::default(),
            instances: HashMap::default(),
            flows: Flows::default(),
            origins: HashMap::default(),
            unknown: HashSet::default(),
            edges: HashSet::default(),
            cleanups: HashSet::default(),
            packed_fields: HashSet::default(),
            unpacked_fields: HashSet::default(),
            roots,
            specializations: None,
            resolved: 0,
            callback_calls: Vec::new(),
            resolved_callbacks: HashSet::default(),
        };
        let called = graph.parts.iter().flat_map(|part| &part.calls);
        let called = called.flat_map(|call| &call.targets);
        let entered = graph.bodies.values().flat_map(|body| &body.calls);
        let incoming = (called.chain(entered))
            .map(|callable| declared_body(checker, *callable))
            .collect::<HashSet<_>>();
        let mut bodies = (graph.bodies.keys().copied())
            .filter(|body| solver.bodies.contain(*body) && !graph.closures.contains(body))
            .collect::<Vec<_>>();
        bodies.sort();
        for body in &bodies {
            if !incoming.contains(body) {
                let _ = solver.root(*body);
            }
        }
        solver.propagate();
        // An otherwise unreachable recursive component still has to obey the hook
        // contract. Seed only components not already instantiated by a real call.
        for body in bodies {
            // A seed that adds no context leaves the fixpoint unchanged.
            if solver.root(body) {
                solver.propagate();
            }
        }
        solver
    }

    /// Whether what reaches `value` is not all known.
    fn is_unknown(&self, value: ScopedValue) -> bool {
        self.unknown.contains(&value) || self.origins.get(&value).is_none_or(HashSet::is_empty)
    }

    fn callbacks(self) -> Callbacks {
        let mut known = HashMap::<Span, HashSet<Span>>::default();
        let mut captures = HashMap::<Span, Vec<_>>::default();
        let mut unknown_calls = HashSet::default();
        for context in 0..self.contexts.len() {
            let owner = self.contexts[context].body;
            let calls = self.facts.by_body.get(&owner).map(|facts| &facts.calls);
            for call in calls.into_iter().flatten() {
                let Some(callee) = call.callee else {
                    continue;
                };
                let callee = self.scoped(context, callee);
                if self.is_unknown(callee) {
                    unknown_calls.insert(call.site);
                    continue;
                }
                let targets = captures.entry(call.site).or_default();
                for origin in &self.origins[&callee] {
                    known.entry(call.site).or_default().insert(origin.body);
                    self.add_target(targets, context, *origin);
                }
            }
        }
        // Expose the same solved origins for function-valued arguments, not only
        // their eventual invocation sites. Formal inputs stay symbolic in ownership.
        let mut contexts_of = HashMap::<Span, Vec<usize>>::default();
        for (context, definition) in self.contexts.iter().enumerate() {
            let contexts = contexts_of.entry(definition.body).or_default();
            contexts.push(context);
        }
        let mut values = HashMap::<Span, Vec<_>>::default();
        let mut unknown_values = HashSet::default();
        for span in self.graph.parts.iter().flat_map(|part| &part.callables) {
            let value = Value::Expression(*span);
            let owner = self.graph.owner(self.checker, value);
            for &context in owner
                .and_then(|owner| contexts_of.get(&owner))
                .into_iter()
                .flatten()
            {
                let value = self.scoped(context, value);
                if self.is_unknown(value) {
                    unknown_values.insert(*span);
                    continue;
                }
                let targets = values.entry(*span).or_default();
                for origin in &self.origins[&value] {
                    self.add_target(targets, context, *origin);
                }
            }
        }
        known.retain(|site, _| !unknown_calls.contains(site));
        captures.retain(|site, _| !unknown_calls.contains(site));
        values.retain(|span, _| !unknown_values.contains(span));
        for targets in captures.values_mut().chain(values.values_mut()) {
            targets.sort();
        }
        Callbacks {
            callback_values: values,
            callback_captures: captures,
            known_callback_targets: known
                .into_iter()
                .map(|(site, targets)| {
                    let mut targets = targets.into_iter().collect::<Vec<_>>();
                    targets.sort();
                    (site, targets)
                })
                .collect(),
        }
    }

    fn add_target(
        &self,
        targets: &mut Vec<crate::ownership::CallbackCaptureTarget>,
        context: usize,
        origin: Origin,
    ) {
        let target = self.callback_target(context, origin);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }

    fn blockers(mut self) -> HashMap<Span, Span> {
        for context in 0..self.contexts.len() {
            let owner = self.contexts[context].body;
            let calls = self.facts.by_body.get(&owner).map(|facts| &facts.calls);
            let unknown = calls.into_iter().flatten().find(|call| {
                (call.callee).is_some_and(|callee| self.is_unknown(self.scoped(context, callee)))
            });
            if let Some(call) = unknown {
                self.contexts[context].blocking.get_or_insert(call.site);
            }
        }
        for (caller, environment, site, value) in &self.cleanups {
            let value = self.scoped(*environment, *value);
            if self.is_unknown(value) {
                self.contexts[*caller].blocking.get_or_insert(*site);
            }
        }
        // A context reports its own blocking site, else the earliest site it
        // reaches through a callee. Compiler-owned sources cannot be shown, so a
        // site inside one is reported at the call that entered it.
        let direct = self
            .contexts
            .iter()
            .map(|context| context.blocking.is_some())
            .collect::<Vec<_>>();
        loop {
            let mut changed = false;
            for &(caller, callee, call_site) in &self.edges {
                if direct[caller] {
                    continue;
                }
                let Some(site) = self.contexts[callee].blocking else {
                    continue;
                };
                let site = if site.source.is_compiler_owned() {
                    call_site
                } else {
                    site
                };
                if self.contexts[caller]
                    .blocking
                    .is_none_or(|current| site < current)
                {
                    self.contexts[caller].blocking = Some(site);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut blockers = HashMap::default();
        for context in self.contexts {
            if let Some(site) = context.blocking {
                blockers
                    .entry(context.body)
                    .and_modify(|old: &mut Span| *old = (*old).min(site))
                    .or_insert(site);
            }
        }
        blockers
    }
}

impl Solver<'_, '_> {
    fn callback_target(
        &self,
        context: usize,
        origin: Origin,
    ) -> crate::ownership::CallbackCaptureTarget {
        crate::ownership::CallbackCaptureTarget {
            declaration: origin.body,
            captures: self
                .checker
                .closures
                .get(&ClosureId::from_span(origin.body))
                .into_iter()
                .flat_map(|closure| &closure.captures)
                .map(|capture| {
                    (
                        capture.environment_binding_id,
                        self.capture_sources(
                            context,
                            self.scoped(
                                origin.environment,
                                Value::Binding(capture.source_binding_id),
                            ),
                        ),
                    )
                })
                .collect(),
        }
    }
}

impl Solver<'_, '_> {
    fn capture_sources(
        &self,
        caller: usize,
        captured: ScopedValue,
    ) -> Vec<crate::ownership::CallbackCapturePlace> {
        use crate::ownership::{CallbackCapturePlace, CallbackCaptureSource};
        let mut pending = vec![captured];
        let mut visited = HashSet::default();
        while let Some(value) = pending.pop() {
            if !visited.insert(value) {
                continue;
            }
            pending.extend(self.flows.predecessors(value));
        }
        let mut context = Some(caller);
        let mut callers = Vec::new();
        while let Some(index) = context {
            let mut sources = visited
                .iter()
                .filter_map(|value| {
                    if value.0 != Some(index) {
                        return None;
                    }
                    match value.1 {
                        Value::Binding(binding) => Some(CallbackCaptureSource::Binding(binding)),
                        Value::Expression(span) => Some(CallbackCaptureSource::Expression(span)),
                        _ => None,
                    }
                })
                .collect::<Vec<_>>();
            if sources
                .iter()
                .any(|source| matches!(source, CallbackCaptureSource::Binding(_)))
            {
                sources.retain(|source| matches!(source, CallbackCaptureSource::Binding(_)));
            }
            if !sources.is_empty() {
                sources.sort();
                sources.dedup();
                return sources
                    .into_iter()
                    .map(|source| CallbackCapturePlace {
                        source,
                        callers: callers.clone(),
                    })
                    .collect();
            }
            let current = &self.contexts[index];
            if let Some(entry) = current.entry {
                callers.push(entry);
            }
            context = current.parent;
        }
        Vec::new()
    }

    /// Returns whether the body gained a root context.
    fn root(&mut self, body: Span) -> bool {
        // Authored signatures must be inferred even without a concrete caller.
        // Execution cleanup checks still use only registered specializations.
        let mut declarations = if matches!(
            self.checker.callable_body_program,
            CallableBodyProgram::Authored(_)
        ) {
            self.checker
                .composition
                .callable_templates
                .iter()
                .filter_map(|(effective, template)| {
                    (template.declaration == body).then_some(*effective)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if declarations.is_empty() {
            declarations.push(body);
        }
        declarations.sort();
        let before = self.contexts.len();
        for effective in declarations {
            if self.effective_bodies.contains(&effective) {
                continue;
            }
            let specializations = match self.roots {
                Roots::Executable if effective != body => self
                    .checker
                    .callable_instances
                    .iter()
                    .filter(|instance| instance.declaration == effective)
                    .map(|instance| {
                        instance
                            .bindings
                            .iter()
                            .map(|(name, ty)| (name.clone(), self.checker.types.resolved(*ty)))
                            .collect()
                    })
                    .collect(),
                Roots::Executable => self
                    .specializations
                    .get_or_insert_with(|| cleanup_effects::Specializations::new(self.checker))
                    .of(effective),
                Roots::AuthoredContract => vec![HashMap::default()],
            };
            for bindings in specializations {
                let instance = BodyInstance::new(
                    self.checker.callable_body_program,
                    effective,
                    bindings,
                    &self.checker.composition,
                );
                let context = self.instantiate(effective, instance, None, None, None);
                for (_, parameter) in self
                    .graph
                    .bodies
                    .get(&body)
                    .into_iter()
                    .flat_map(|body| &body.parameters)
                {
                    if let Some(parameter) = parameter {
                        self.unknown
                            .insert(ScopedValue(Some(context), Value::Binding(*parameter)));
                    }
                }
            }
        }
        self.contexts.len() != before
    }

    fn scoped(&self, context: usize, value: Value) -> ScopedValue {
        self.scoped_owned(context, (value, self.graph.owner(self.checker, value)))
    }

    fn scoped_owned(&self, context: usize, (value, owner): Owned) -> ScopedValue {
        let Some(owner) = owner else {
            return ScopedValue(None, value);
        };
        let mut current = Some(context);
        while let Some(index) = current {
            let candidate = &self.contexts[index];
            if candidate.body == owner {
                return ScopedValue(Some(index), value);
            }
            current = candidate.environment.or(candidate.parent);
        }
        ScopedValue(Some(context), value)
    }

    fn instantiate(
        &mut self,
        effective: Span,
        instance: BodyInstance,
        parent: Option<usize>,
        entry: Option<Span>,
        environment: Option<usize>,
    ) -> usize {
        let body = instance.declaration;
        let index = self.contexts.len();
        self.contexts.push(Context {
            body,
            effective,
            parent,
            entry,
            environment,
            instance,
            blocking: self.graph.bodies.get(&body).and_then(|body| body.blocking),
        });
        self.effective_bodies.insert(effective);
        if index == 0 {
            for (source, target) in &self.facts.shared_flows {
                self.flows
                    .insert((ScopedValue(None, *source), ScopedValue(None, *target)));
            }
        }
        let facts = self.facts.by_body.remove(&body).unwrap_or_default();
        for (source, target) in &facts.flows {
            let flow = (
                self.scoped_owned(index, *source),
                self.scoped_owned(index, *target),
            );
            self.flows.insert(flow);
        }
        for (source, target, field) in &facts.packed_fields {
            let packed = (
                self.scoped_owned(index, *source),
                self.scoped_owned(index, *target),
                *field,
            );
            self.packed_fields.insert(packed);
        }
        for (source, target, field) in &facts.unpacked_fields {
            let unpacked = (
                self.scoped_owned(index, *source),
                self.scoped_owned(index, *target),
                *field,
            );
            self.unpacked_fields.insert(unpacked);
        }
        for closure in &facts.closures {
            let value = self.scoped(index, Value::Expression(*closure));
            self.origins.entry(value).or_default().insert(Origin {
                body: *closure,
                environment: index,
            });
        }
        if let Some(environment) = environment {
            if let Some(closure) = self.checker.closures.get(&ClosureId::from_span(body)) {
                for capture in &closure.captures {
                    let source =
                        self.scoped(environment, Value::Binding(capture.source_binding_id));
                    let captured =
                        self.scoped(index, Value::Binding(capture.environment_binding_id));
                    self.flows.insert((source, captured));
                    if capture.mode == ClosureCaptureMode::Writable {
                        self.flows.insert((captured, source));
                    }
                }
            }
        }
        for (site, value) in &facts.cleanups {
            self.cleanups.insert((index, index, *site, *value));
        }
        let generic_cleanups = facts.generic_cleanups.clone();
        self.facts.by_body.insert(body, facts);
        for (site, ty, value) in generic_cleanups {
            let ty = self.contexts[index].instance.substitute(ty);
            let mut effects = cleanup_effects::Effects::default();
            self.checker
                .drop_effects(&ty, value, &mut HashSet::default(), &mut effects);
            self.cleanup_effects(index, index, site, &effects);
        }
        index
    }

    fn call(&mut self, caller: usize, call: &Call, body: Span, environment: Option<usize>) {
        let effective = body;
        if !self.bodies.contain(declared_body(self.checker, body)) {
            return;
        }
        let instance = if let Some(environment) = environment {
            let mut instance = self.contexts[environment].instance.clone();
            instance.declaration = body;
            instance
        } else {
            BodyInstance::new(
                self.checker.callable_body_program,
                effective,
                self.call_bindings(caller, call, environment),
                &self.checker.composition,
            )
        };
        let body = instance.declaration;
        if !self.graph.bodies.contains_key(&body) {
            return;
        }
        let mut identity_bindings = instance
            .substitutions
            .iter()
            .map(|(name, ty)| (name.clone(), ty.clone()))
            .collect::<Vec<_>>();
        identity_bindings.sort_by(|left, right| left.0.cmp(&right.0));
        let crosses = environment.is_some()
            || call.callee.is_some()
            || self.callable_crosses(caller, call, body, &instance);
        let key = Instance {
            caller: crosses.then_some((caller, call.site)),
            body: effective,
            environment,
            bindings: identity_bindings,
        };
        let callee = if let Some(existing) = self.instances.get(&key) {
            *existing
        } else {
            let mut ancestor = Some(caller);
            let mut recursive = None;
            while let Some(index) = ancestor {
                if self.contexts[index].effective == effective
                    && self.contexts[index].instance == instance
                {
                    recursive = Some(index);
                    break;
                }
                ancestor = self.contexts[index].parent;
            }
            let callee = recursive.unwrap_or_else(|| {
                self.instantiate(
                    effective,
                    instance,
                    Some(caller),
                    Some(call.site),
                    environment,
                )
            });
            self.instances.insert(key, callee);
            callee
        };
        self.edges.insert((caller, callee, call.site));
        self.flows.insert((
            self.scoped(callee, Value::Returned(body)),
            self.scoped(caller, Value::Expression(call.site)),
        ));
        if let Some(Value::Expression(callback)) = call.callee {
            self.flows.insert((
                self.scoped(callee, Value::Returned(body)),
                self.scoped(caller, Value::CallbackReturned(callback)),
            ));
        }
        let entered = &self.graph.bodies[&body];
        let bound = call.bound(entered);
        for ((_, argument), parameter) in call.arguments.iter().zip(bound) {
            if let Some(binding) = parameter.and_then(|index| entered.parameters[index].1) {
                let argument = self.scoped(caller, *argument);
                let parameter = self.scoped(callee, Value::Binding(binding));
                self.flows.insert((argument, parameter));
                if self.checker.lends_place(binding) {
                    self.flows.insert((parameter, argument));
                }
            }
        }
    }

    /// Whether a callable value can cross this call: a parameter or the
    /// result whose type can hold one.
    fn callable_crosses(
        &self,
        caller: usize,
        call: &Call,
        body: Span,
        instance: &BodyInstance,
    ) -> bool {
        let result = self
            .checker
            .expression_types
            .get(&call.site)
            .map(|ty| self.contexts[caller].instance.substitute(ty));
        if result.is_none_or(|ty| self.holds_callable(&ty, &mut HashSet::default())) {
            return true;
        }
        self.graph.bodies[&body]
            .parameters
            .iter()
            .any(|(_, binding)| {
                binding
                    .and_then(|binding| {
                        self.checker.binding_resolution.declarations_by_id[&binding]
                            .source_type
                            .as_ref()
                    })
                    .is_none_or(|ty| {
                        self.holds_callable(&instance.substitute(ty), &mut HashSet::default())
                    })
            })
    }

    /// Whether a value of `ty` can hold a callable in storage that is scoped
    /// to a context. A class or interface keeps its properties as shared
    /// facts, so only its type arguments are followed; an unresolved type
    /// parameter or `mixed` may hold anything.
    fn holds_callable(&self, ty: &ResolvedType, visited: &mut HashSet<ResolvedType>) -> bool {
        if !visited.insert(ty.clone()) {
            return false;
        }
        match ty {
            ResolvedType::Void
            | ResolvedType::Integer(_)
            | ResolvedType::Float(_)
            | ResolvedType::String
            | ResolvedType::Bytes
            | ResolvedType::ByteRegion(_)
            | ResolvedType::Bool
            | ResolvedType::Null
            | ResolvedType::Error => false,
            ResolvedType::Nullable(inner)
            | ResolvedType::TypedArray(inner)
            | ResolvedType::List(inner)
            | ResolvedType::Set(inner)
            | ResolvedType::SortedSet(inner)
            | ResolvedType::PriorityQueue(inner)
            | ResolvedType::Deque(inner)
            | ResolvedType::SharedHandle(_, inner) => self.holds_callable(inner, visited),
            ResolvedType::Dictionary(key, value) | ResolvedType::SortedDictionary(key, value) => {
                self.holds_callable(key, visited) || self.holds_callable(value, visited)
            }
            ResolvedType::Class(class) | ResolvedType::Interface(class) => class
                .arguments
                .iter()
                .any(|argument| self.holds_callable(argument, visited)),
            ResolvedType::Enum(enum_type) => {
                if enum_type
                    .arguments
                    .iter()
                    .any(|argument| self.holds_callable(argument, visited))
                {
                    return true;
                }
                let Some(definition) = self.checker.enums.get(&enum_type.name) else {
                    return true;
                };
                let arguments = definition
                    .type_params
                    .iter()
                    .map(|parameter| parameter.name.clone())
                    .zip(enum_type.arguments.iter().cloned())
                    .collect::<HashMap<_, _>>();
                definition.cases.iter().any(|case| {
                    case.payload.iter().any(|field| {
                        self.holds_callable(
                            &crate::types::substitute_resolved_type(
                                &self.checker.types.resolved(field.ty),
                                &arguments,
                            ),
                            visited,
                        )
                    })
                })
            }
            // A callable, `mixed`, or a type not resolved here.
            _ => true,
        }
    }

    fn call_bindings(
        &self,
        caller: usize,
        call: &Call,
        environment: Option<usize>,
    ) -> HashMap<String, ResolvedType> {
        let outer = &self.contexts[environment.unwrap_or(caller)].instance;
        if environment.is_some() {
            return outer.substitutions.clone();
        }
        let mut bindings = HashMap::default();
        let target = self.checker.call_targets.get(&call.site).or_else(|| {
            self.checker
                .property_accessor_calls
                .get(&call.site)
                .and_then(|calls| calls.getter.as_ref().or(calls.setter.as_ref()))
                .map(|call| &call.target)
        });
        if let Some(CallableTarget::Method { class_type, .. }) = target {
            if let Some(class) = self.checker.classes.get(&class_type.name) {
                bindings.extend(
                    class
                        .type_params
                        .iter()
                        .zip(&class_type.arguments)
                        .map(|(parameter, ty)| (parameter.name.clone(), outer.substitute(ty))),
                );
            }
        }
        if let Some(pending) = self.checker.pending_generic_calls.get(&call.site) {
            bindings.extend(pending.inference.bindings.iter().map(|(name, ty)| {
                (
                    name.clone(),
                    outer.substitute(&self.checker.types.resolved(*ty)),
                )
            }));
        }
        bindings.extend(
            call.bindings
                .iter()
                .map(|(name, ty)| (name.clone(), outer.substitute(ty))),
        );
        bindings
    }

    fn cleanup_effects(
        &mut self,
        caller: usize,
        environment: usize,
        site: Span,
        effects: &cleanup_effects::Effects,
    ) {
        // Symbolic release obligations are checked again for executable instances.
        if effects.unknown
            || (matches!(self.roots, Roots::Executable) && !effects.generic.is_empty())
        {
            self.contexts[caller].blocking.get_or_insert(site);
        }
        for callback in &effects.callbacks {
            self.cleanups.insert((caller, environment, site, *callback));
        }
        for (target, class) in &effects.targets {
            self.call(
                caller,
                &Call {
                    owner: self.contexts[caller].body,
                    site,
                    targets: vec![*target],
                    callee: None,
                    arguments: Vec::new(),
                    bindings: self.checker.drop_target_bindings(class),
                },
                *target,
                None,
            );
        }
    }

    /// Resolves a call of a callable value for each callable that newly
    /// reached it.
    fn callback_call(&mut self, position: usize) {
        let (caller, call) = self.callback_calls[position];
        let Some(callee) = call.callee else {
            return;
        };
        let origins = self
            .origins
            .get(&self.scoped(caller, callee))
            .cloned()
            .unwrap_or_default();
        for origin in origins {
            if self.resolved_callbacks.insert((position, origin)) {
                self.call(caller, call, origin.body, Some(origin.environment));
            }
        }
    }

    /// Resolves the calls of a new context's body.
    fn context_calls(&mut self, caller: usize) {
        let owner = self.contexts[caller].body;
        let calls = self
            .facts
            .by_body
            .get(&owner)
            .map(|facts| facts.calls.clone())
            .unwrap_or_default();
        for call in calls {
            if call.callee.is_some() {
                self.callback_calls.push((caller, call));
                self.callback_call(self.callback_calls.len() - 1);
                continue;
            }
            if !call.targets.iter().any(|target| {
                self.graph
                    .bodies
                    .contains_key(&declared_body(self.checker, *target))
                    || self.graph.nonblocking_contracts.contains(target)
            }) {
                self.contexts[caller].blocking.get_or_insert(call.site);
            }
            for target in &call.targets {
                self.call(caller, call, *target, None);
            }
        }
        if let Some(body) = self.graph.bodies.get(&owner) {
            for target in &body.calls {
                self.call(
                    caller,
                    &Call {
                        owner,
                        site: *target,
                        targets: vec![*target],
                        callee: None,
                        arguments: Vec::new(),
                        bindings: self.contexts[caller].instance.substitutions.clone(),
                    },
                    *target,
                    None,
                );
            }
        }
    }

    fn propagate(&mut self) {
        loop {
            let before = (
                self.contexts.len(),
                self.flows.len(),
                self.origins.values().map(HashSet::len).sum::<usize>(),
                self.unknown.len(),
                self.cleanups.len(),
            );
            self.propagate_values();
            self.propagate_fields();
            // Resolving a call again changes nothing, so only new contexts
            // and callables that newly reached a call have work left.
            for position in 0..self.callback_calls.len() {
                self.callback_call(position);
            }
            for caller in self.resolved..self.contexts.len() {
                self.context_calls(caller);
                self.resolved = caller + 1;
            }
            for (caller, environment, site, value) in self.cleanups.clone() {
                let origins = self
                    .origins
                    .get(&self.scoped(environment, value))
                    .cloned()
                    .unwrap_or_default();
                for origin in origins {
                    if let Some(mut effects) =
                        self.graph.closure_cleanups.get(&origin.body).cloned()
                    {
                        for (ty, value) in std::mem::take(&mut effects.generic) {
                            let ty = self.contexts[origin.environment].instance.substitute(&ty);
                            self.checker.drop_effects(
                                &ty,
                                value,
                                &mut HashSet::default(),
                                &mut effects,
                            );
                        }
                        self.cleanup_effects(caller, origin.environment, site, &effects);
                    }
                }
            }
            let after = (
                self.contexts.len(),
                self.flows.len(),
                self.origins.values().map(HashSet::len).sum::<usize>(),
                self.unknown.len(),
                self.cleanups.len(),
            );
            if before == after {
                break;
            }
        }
    }

    /// Saturates origins and unknown provenance along the value flows: a
    /// value is revisited only when what reaches it grows.
    fn propagate_values(&mut self) {
        let mut pending = self
            .origins
            .keys()
            .chain(self.unknown.iter())
            .copied()
            .collect::<Vec<_>>();
        while let Some(source) = pending.pop() {
            let unknown = self.unknown.contains(&source);
            let origins = self.origins.get(&source).cloned().unwrap_or_default();
            for target in self.flows.successors(source).to_vec() {
                let mut grew = unknown && self.unknown.insert(target);
                if !origins.is_empty() {
                    let reached = self.origins.entry(target).or_default();
                    let before = reached.len();
                    reached.extend(origins.iter().copied());
                    grew |= reached.len() != before;
                }
                if grew {
                    pending.push(target);
                }
            }
        }
    }

    fn propagate_fields(&mut self) {
        // Match construction and extraction through ordinary alias/call flows.
        // Saturating finite value edges also handles nested/recursive aggregates
        // without inventing an unbounded stack of symbolic field paths. Each
        // aggregate's reachable extractions are found once, for every field
        // packed into it.
        let mut extractions = HashMap::<ScopedValue, Vec<(ScopedValue, &StoredField)>>::default();
        for (source, target, field) in &self.unpacked_fields {
            extractions
                .entry(*source)
                .or_default()
                .push((*target, *field));
            if self.unknown.contains(source) {
                self.unknown.insert(*target);
            }
        }
        let mut packed = HashMap::<ScopedValue, Vec<(ScopedValue, &StoredField)>>::default();
        for (value, aggregate, field) in &self.packed_fields {
            packed.entry(*aggregate).or_default().push((*value, field));
        }
        let mut found = Vec::new();
        for (aggregate, values) in &packed {
            let mut pending = vec![*aggregate];
            let mut seen = HashSet::default();
            while let Some(current) = pending.pop() {
                if !seen.insert(current) {
                    continue;
                }
                for (target, selected) in extractions.get(&current).into_iter().flatten() {
                    for (value, field) in values {
                        if selected.overlaps(field) {
                            found.push((*value, *target));
                        }
                    }
                }
                pending.extend(self.flows.successors(current));
            }
        }
        for flow in found {
            self.flows.insert(flow);
        }
    }
}
