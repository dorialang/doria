//! Finds the bodies that can decide what a callable value is.
//!
//! Which callable a value holds, and where the values that a closure captures
//! come from, follows from the value flows that lead to it. So starting at the
//! values in question and going back along every flow reaches everything that
//! matters. The flows taken here ignore from which call a body is entered and
//! so include every flow that the solver can find for one call. The callers of
//! a body matter too, because they tell the ways to enter it. A body that is
//! neither leads only to bodies that are not either, and the solver leaves
//! them out.
//!
//! Whether a body may block also depends on every body that it can enter.

use super::*;
use crate::semantics::callable_contracts::BodyInstance;

/// One part's facts by the value they lead to.
#[derive(Default)]
struct Sources<'a> {
    flows: HashMap<Value, Vec<Value>>,
    /// The calls whose result a value is.
    results: HashMap<Value, Vec<&'a Call>>,
    /// The calls that take a value as an argument.
    arguments: HashMap<Value, Vec<&'a Call>>,
}

struct Search<'a, 'program> {
    checker: &'a Checker<'program>,
    graph: &'a Graph,
    sources: HashMap<usize, Sources<'a>>,
    /// The flows into values that no body owns.
    shared: Option<HashMap<Value, Vec<Value>>>,
    /// The calls that may enter a body.
    callers: HashMap<Span, Vec<&'a Call>>,
    /// The calls in a body.
    calls: HashMap<Span, Vec<&'a Call>>,
    seen: HashSet<Value>,
    pending: Vec<Value>,
    /// Whether the results of calls of callable values matter, and what those
    /// calls hand over.
    callback_results: bool,
    callback_arguments: bool,
}

/// The bodies needed to know, for every body, what its callable values hold
/// and where its closures take their captures from.
pub(super) fn callable_bodies(checker: &Checker<'_>, graph: &Graph) -> HashSet<Span> {
    let mut search = Search::new(checker, graph);
    for part in &graph.parts {
        let callables = part.callables.iter().chain(&part.closures);
        (search.pending).extend(callables.map(|span| Value::Expression(*span)));
    }
    for closure in &graph.closures {
        let closure = checker.closures.get(&ClosureId::from_span(*closure));
        for capture in closure.into_iter().flat_map(|closure| &closure.captures) {
            let source = Value::Binding(capture.source_binding_id);
            search.pending.push(source);
        }
    }
    search.run();
    let found = search.found();
    search.with_callers(found)
}

/// The bodies needed to know whether one of `asked` may block, unless that
/// could be any.
pub(super) fn blocking_bodies(
    checker: &Checker<'_>,
    graph: &Graph,
    asked: &HashSet<Span>,
) -> Option<HashSet<Span>> {
    let mut search = Search::new(checker, graph);
    let entered = search.entered(asked)?;
    search.run();
    let found = search.found().into_iter().chain(entered).collect();
    Some(search.with_callers(found))
}

/// Where the body of a callable is written.
pub(super) fn declared_body(checker: &Checker<'_>, callable: Span) -> Span {
    BodyInstance::new(
        checker.callable_body_program,
        callable,
        HashMap::default(),
        &checker.composition,
    )
    .declaration
}

impl<'a, 'program> Search<'a, 'program> {
    /// Starts at every callable value that is called.
    fn new(checker: &'a Checker<'program>, graph: &'a Graph) -> Self {
        let mut search = Self {
            checker,
            graph,
            sources: HashMap::default(),
            shared: None,
            callers: HashMap::default(),
            calls: HashMap::default(),
            seen: HashSet::default(),
            pending: Vec::new(),
            callback_results: false,
            callback_arguments: false,
        };
        for call in graph.parts.iter().flat_map(|part| &part.calls) {
            search.calls.entry(call.owner).or_default().push(call);
            search.pending.extend(call.callee);
            for target in &call.targets {
                let target = declared_body(checker, *target);
                search.callers.entry(target).or_default().push(call);
            }
        }
        search
    }

    fn run(&mut self) {
        while let Some(value) = self.pending.pop() {
            if self.seen.insert(value) {
                self.visit(value);
            }
        }
    }

    /// The bodies that running `asked` can enter. Adds the callable values
    /// that those bodies release. `None` where a released type is only known
    /// for one instance, because its destructor can be any.
    fn entered(&mut self, asked: &HashSet<Span>) -> Option<HashSet<Span>> {
        let mut releases = HashMap::<Span, Vec<Value>>::default();
        for (body, _, value) in &self.graph.cleanups {
            releases.entry(*body).or_default().push(*value);
        }
        let generic = self.graph.generic_cleanups.iter();
        let generic = generic.map(|(body, ..)| *body).collect::<HashSet<_>>();
        let mut entered = HashSet::default();
        let mut pending = asked.iter().copied().collect::<Vec<_>>();
        let mut any_closure = false;
        while let Some(body) = pending.pop() {
            if !entered.insert(body) {
                continue;
            }
            if generic.contains(&body) {
                return None;
            }
            let mut callables = releases.contains_key(&body);
            self.pending
                .extend(releases.remove(&body).into_iter().flatten());
            for call in self.calls.get(&body).into_iter().flatten() {
                callables |= call.callee.is_some();
                pending.extend(
                    call.targets
                        .iter()
                        .map(|body| declared_body(self.checker, *body)),
                );
            }
            let calls = self
                .graph
                .bodies
                .get(&body)
                .into_iter()
                .flat_map(|body| &body.calls);
            pending.extend(calls.map(|body| declared_body(self.checker, *body)));
            // Calling or releasing a callable value can enter any closure and
            // release what any closure captured.
            if callables && !std::mem::replace(&mut any_closure, true) {
                pending.extend(&self.graph.closures);
                for effects in self.graph.closure_cleanups.values() {
                    if !effects.generic.is_empty() {
                        return None;
                    }
                    self.pending.extend(&effects.callbacks);
                    let targets = effects.targets.iter();
                    pending.extend(targets.map(|(body, _)| declared_body(self.checker, *body)));
                }
            }
        }
        Some(entered)
    }

    /// The bodies whose parts hold what was seen.
    fn found(&self) -> HashSet<Span> {
        let parts = self.graph.part_of.iter();
        parts
            .filter(|(_, part)| self.sources.contains_key(*part))
            .map(|(body, _)| *body)
            .collect()
    }

    fn part(&self, value: Value) -> Option<usize> {
        let owner = self.graph.owner(self.checker, value)?;
        self.graph.part_of.get(&owner).copied()
    }

    fn visit(&mut self, value: Value) {
        let Some(part) = self.part(value) else {
            self.visit_shared(value);
            return;
        };
        if !self.sources.contains_key(&part) {
            let sources = self.index(part);
            self.sources.insert(part, sources);
        }
        let sources = &self.sources[&part];
        let calls =
            |calls: &HashMap<Value, Vec<&'a Call>>| calls.get(&value).cloned().unwrap_or_default();
        let (results, arguments) = (calls(&sources.results), calls(&sources.arguments));
        (self.pending).extend(sources.flows.get(&value).into_iter().flatten());
        for call in results {
            for target in &call.targets {
                let body = declared_body(self.checker, *target);
                self.pending.push(Value::Returned(body));
            }
            if call.callee.is_some() {
                self.add_callback_results();
            }
        }
        // A callee may put something else into a place it was lent.
        for call in arguments {
            for target in &call.targets {
                let body = declared_body(self.checker, *target);
                self.lent_parameters(call, body, value);
            }
            if call.callee.is_some() {
                for closure in &self.graph.closures {
                    self.lent_parameters(call, *closure, value);
                }
            }
        }
        match value {
            Value::Binding(binding) => self.visit_parameter(binding),
            Value::CallbackReturned(_) => self.add_callback_results(),
            _ => {}
        }
    }

    /// A value that no body owns takes what any body puts into it.
    fn visit_shared(&mut self, value: Value) {
        let (graph, checker) = (self.graph, self.checker);
        let shared = self.shared.get_or_insert_with(|| {
            let mut shared = HashMap::<Value, Vec<Value>>::default();
            for (source, target) in graph.parts.iter().flat_map(|part| &part.flows) {
                let unowned = match target {
                    Value::Property(_) => true,
                    Value::Binding(binding) => (checker.binding_resolution)
                        .declarations_by_id
                        .get(binding)
                        .is_none_or(|binding| binding.owner == LexicalOwner::TopLevel),
                    _ => false,
                };
                if unowned {
                    shared.entry(*target).or_default().push(*source);
                }
            }
            shared
        });
        (self.pending).extend(shared.get(&value).into_iter().flatten());
    }

    /// What a parameter receives from every call that may enter its body.
    fn visit_parameter(&mut self, binding: BindingId) {
        let Some(Some(body)) = (self.checker.binding_resolution.declarations_by_id)
            .get(&binding)
            .map(|_| self.graph.owner(self.checker, Value::Binding(binding)))
        else {
            return;
        };
        let Some(index) = (self.graph.bodies.get(&body))
            .and_then(|body| (body.parameters.iter()).position(|(_, id)| *id == Some(binding)))
        else {
            return;
        };
        if self.graph.closures.contains(&body) {
            if !std::mem::replace(&mut self.callback_arguments, true) {
                let calls = self.graph.parts.iter().flat_map(|part| &part.calls);
                let calls = calls.filter(|call| call.callee.is_some());
                let arguments = calls.flat_map(|call| &call.arguments);
                self.pending.extend(arguments.map(|(_, value)| *value));
            }
            return;
        }
        for call in self.callers.get(&body).into_iter().flatten() {
            let given = call
                .arguments
                .iter()
                .zip(call.bound(&self.graph.bodies[&body]));
            let given = given.filter(|(_, parameter)| *parameter == Some(index));
            self.pending.extend(given.map(|((_, value), _)| *value));
        }
    }

    fn lent_parameters(&mut self, call: &Call, body: Span, value: Value) {
        let Some(body) = self.graph.bodies.get(&body) else {
            return;
        };
        for ((_, argument), parameter) in call.arguments.iter().zip(call.bound(body)) {
            let binding = parameter.and_then(|index| body.parameters[index].1);
            let Some(binding) = binding.filter(|_| *argument == value) else {
                continue;
            };
            if self.checker.lends_place(binding) {
                self.pending.push(Value::Binding(binding));
            }
        }
    }

    fn add_callback_results(&mut self) {
        if !std::mem::replace(&mut self.callback_results, true) {
            let closures = self.graph.closures.iter();
            (self.pending).extend(closures.map(|closure| Value::Returned(*closure)));
        }
    }

    fn index(&self, part: usize) -> Sources<'a> {
        let part = &self.graph.parts[part];
        let mut sources = Sources::default();
        let mut flow = |source, target| {
            sources.flows.entry(target).or_default().push(source);
        };
        for (source, target) in &part.flows {
            flow(*source, *target);
        }
        // What a field gives out was put into a value that reaches it.
        for (value, aggregate, _) in &part.packed_fields {
            flow(*value, *aggregate);
        }
        for (aggregate, value, _) in &part.unpacked_fields {
            flow(*aggregate, *value);
        }
        for closure in &part.closures {
            let closure = self.checker.closures.get(&ClosureId::from_span(*closure));
            for capture in closure.into_iter().flat_map(|closure| &closure.captures) {
                let outside = Value::Binding(capture.source_binding_id);
                let inside = Value::Binding(capture.environment_binding_id);
                flow(outside, inside);
                if capture.mode == ClosureCaptureMode::Writable {
                    flow(inside, outside);
                }
            }
        }
        for call in &part.calls {
            let result = Value::Expression(call.site);
            sources.results.entry(result).or_default().push(call);
            for (_, argument) in &call.arguments {
                sources.arguments.entry(*argument).or_default().push(call);
            }
        }
        sources
    }

    /// `found` and every body that can lead to one of them.
    fn with_callers(&self, found: HashSet<Span>) -> HashSet<Span> {
        let mut bodies_of = HashMap::<usize, Vec<Span>>::default();
        for (body, part) in &self.graph.part_of {
            bodies_of.entry(*part).or_default().push(*body);
        }
        let mut entered_by = HashMap::<Span, Vec<Span>>::default();
        for (caller, body) in &self.graph.bodies {
            for target in &body.calls {
                let target = declared_body(self.checker, *target);
                entered_by.entry(target).or_default().push(*caller);
            }
        }
        let mut pending = found.into_iter().collect::<Vec<_>>();
        let mut bodies = HashSet::default();
        while let Some(body) = pending.pop() {
            if bodies.contains(&body) {
                continue;
            }
            // A closure and the body around it stay together.
            let part = self.graph.part_of.get(&body);
            let together = part.map_or(std::slice::from_ref(&body), |part| &bodies_of[part]);
            for body in together {
                bodies.insert(*body);
                let calls = self.callers.get(body).into_iter().flatten();
                pending.extend(calls.map(|call| call.owner));
                pending.extend(entered_by.get(body).into_iter().flatten());
            }
        }
        bodies
    }
}
