//! Which variables the rest of a block still uses.

use crate::ast::{self, Argument, Assignment, ElseBranch, Expr, Stmt};
use crate::collections::HashMap;

/// What each variable name meets in the statements of one block, found in one
/// walk at the first question.
pub(super) struct LaterUses<'a> {
    statements: &'a [Stmt],
    events: Option<HashMap<&'a str, Vec<Event>>>,
}

struct Event {
    statement: usize,
    /// Whether the statement uses the variable, and does not only declare
    /// another one of the same name.
    used: bool,
}

impl<'a> LaterUses<'a> {
    pub(super) fn new(block: &'a ast::Block) -> Self {
        Self {
            statements: &block.statements,
            events: None,
        }
    }

    /// Whether the statement at `position` or a later one uses the variable
    /// that `name` means before that statement.
    pub(super) fn contain(&mut self, position: usize, name: &str) -> bool {
        let statements = self.statements;
        let events = self.events.get_or_insert_with(|| find(statements));
        events.get(name).is_some_and(|events| {
            let next = events.partition_point(|event| event.statement < position);
            events.get(next).is_some_and(|event| event.used)
        })
    }
}

fn find(statements: &[Stmt]) -> HashMap<&str, Vec<Event>> {
    let mut events = HashMap::<_, Vec<Event>>::default();
    let mut walk = Walk::default();
    for (position, statement) in statements.iter().enumerate() {
        let mut add = |name, used| {
            let events = events.entry(name).or_default();
            if events
                .last()
                .is_none_or(|event| event.statement != position)
            {
                events.push(Event {
                    statement: position,
                    used,
                });
            }
        };
        walk.statement(statement);
        for name in walk.uses.drain(..) {
            add(name, true);
        }
        if let Stmt::VarDecl(declaration) = statement {
            for binding in &declaration.bindings {
                add(&binding.name, false);
            }
        }
    }
    events
}

#[derive(Default)]
struct Walk<'a> {
    uses: Vec<&'a str>,
    /// How many declarations around the walk hide each name.
    hidden: HashMap<&'a str, usize>,
}

impl<'a> Walk<'a> {
    fn hide(&mut self, name: &'a str) {
        *self.hidden.entry(name).or_default() += 1;
    }

    fn reveal(&mut self, name: &'a str) {
        if let Some(count) = self.hidden.get_mut(name) {
            *count -= 1;
        }
    }

    /// Walks what `names` hide.
    fn hiding(
        &mut self,
        names: impl Iterator<Item = &'a String> + Clone,
        walk: impl FnOnce(&mut Self),
    ) {
        names.clone().for_each(|name| self.hide(name));
        walk(self);
        names.for_each(|name| self.reveal(name));
    }

    fn block(&mut self, block: &'a ast::Block) {
        let mut declared = Vec::new();
        for statement in &block.statements {
            self.statement(statement);
            if let Stmt::VarDecl(declaration) = statement {
                for binding in &declaration.bindings {
                    self.hide(&binding.name);
                    declared.push(&*binding.name);
                }
            }
        }
        for name in declared {
            self.reveal(name);
        }
    }

    fn given(&mut self, given: &'a Option<ast::GivenPrelude>) {
        if let Some(given) = given {
            self.block(&given.block);
        }
    }

    fn finally(&mut self, finally: &'a Option<ast::ControlFlowFinally>) {
        if let Some(finally) = finally {
            self.block(&finally.block);
        }
    }

    fn assignment(&mut self, assignment: &'a Assignment) {
        self.expression(&assignment.target);
        self.expression(&assignment.value);
    }

    fn conditional(&mut self, statement: &'a ast::IfStmt) {
        self.given(&statement.given);
        self.expression(&statement.condition);
        self.block(&statement.then_block);
        match &statement.else_branch {
            Some(ElseBranch::If(statement)) => self.conditional(statement),
            Some(ElseBranch::Block(block)) => self.block(block),
            None => {}
        }
        self.finally(&statement.finally);
    }

    fn statement(&mut self, statement: &'a Stmt) {
        match statement {
            Stmt::Block(block) | Stmt::Unsafe(ast::UnsafeBlock { block, .. }) => self.block(block),
            Stmt::VarDecl(declaration) => self.expression(&declaration.initializer),
            Stmt::Assignment(assignment) => self.assignment(assignment),
            Stmt::Echo { expr, .. } | Stmt::Expr { expr, .. } => self.expression(expr),
            Stmt::Return { expr, .. } => {
                if let Some(expr) = expr {
                    self.expression(expr);
                }
            }
            Stmt::If(statement) => self.conditional(statement),
            Stmt::While(statement) => {
                self.given(&statement.given);
                self.expression(&statement.condition);
                self.block(&statement.body);
                self.finally(&statement.finally);
            }
            Stmt::DoWhile(statement) => {
                self.block(&statement.body);
                self.expression(&statement.condition);
                self.finally(&statement.finally);
            }
            Stmt::For(statement) => self.for_loop(statement),
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            Stmt::Foreach(statement) => {
                self.expression(&statement.iterable);
                let names = statement
                    .first_binding
                    .iter()
                    .chain([&statement.value_binding])
                    .map(|binding| &binding.name);
                self.hiding(names, |walk| walk.block(&statement.body));
            }
            Stmt::Increment(statement) => self.expression(&statement.target),
            Stmt::Throw(statement) => self.expression(&statement.expr),
            Stmt::Try(statement) => {
                self.block(&statement.body);
                for catch in &statement.catches {
                    let names = catch.binding.iter().map(|binding| &binding.name);
                    self.hiding(names, |walk| walk.block(&catch.body));
                }
                if let Some(finally) = &statement.finally {
                    self.block(&finally.body);
                }
            }
        }
    }

    fn for_loop(&mut self, statement: &'a ast::ForStmt) {
        let declared = match &statement.initializer {
            Some(ast::ForInitializer::VarDecl(declaration)) => {
                self.expression(&declaration.initializer);
                &*declaration.bindings
            }
            Some(ast::ForInitializer::Assignment(assignment)) => {
                self.assignment(assignment);
                &[]
            }
            None => &[],
        };
        self.hiding(declared.iter().map(|binding| &binding.name), |walk| {
            if let Some(condition) = &statement.condition {
                walk.expression(condition);
            }
            match &statement.increment {
                Some(ast::ForIncrement::Assignment(assignment)) => walk.assignment(assignment),
                Some(ast::ForIncrement::Increment(increment)) => walk.expression(&increment.target),
                None => {}
            }
            walk.block(&statement.body);
        });
    }

    fn variable(&mut self, name: &'a str) {
        if self.hidden.get(name).is_none_or(|count| *count == 0) {
            self.uses.push(name);
        }
    }

    fn arguments(&mut self, arguments: &'a [Argument]) {
        for argument in arguments {
            self.expression(&argument.value);
        }
    }

    fn expression(&mut self, expression: &'a Expr) {
        match expression {
            Expr::Variable { name, .. } => self.variable(name),
            Expr::InterpolatedString { parts, .. } => {
                for part in parts {
                    if let ast::InterpolatedStringPart::Expr(expr) = part {
                        self.expression(expr);
                    }
                }
            }
            Expr::Array { elements, .. } => {
                for element in elements {
                    if let Some(key) = &element.key {
                        self.expression(key);
                    }
                    self.expression(&element.value);
                }
            }
            Expr::ArrayRepeat { value, count, .. } => {
                self.expression(value);
                self.expression(count);
            }
            Expr::Index {
                collection, index, ..
            } => {
                self.expression(collection);
                self.expression(index);
            }
            Expr::PropertyAccess { object, .. }
            | Expr::IsType { expr: object, .. }
            | Expr::Grouped { expr: object, .. }
            | Expr::Unsafe { expr: object, .. }
            | Expr::Unary { expr: object, .. } => self.expression(object),
            Expr::MethodCall { object, args, .. } => {
                self.expression(object);
                self.arguments(args);
            }
            Expr::FunctionCall { args, .. }
            | Expr::StaticCall { args, .. }
            | Expr::New { args, .. } => self.arguments(args),
            Expr::CallableCall { callee, args, .. } => {
                self.expression(callee);
                self.arguments(args);
            }
            Expr::Binary { left, right, .. }
            | Expr::Range {
                start: left,
                end: right,
                ..
            } => {
                self.expression(left);
                self.expression(right);
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                self.expression(scrutinee);
                for arm in arms {
                    if let ast::MatchPattern::Expression(pattern) = &arm.pattern {
                        self.expression(pattern);
                    }
                    let bound = super::match_pattern_bindings(&arm.pattern);
                    self.hiding(bound.iter().map(|binding| &binding.name), |walk| {
                        walk.expression(&arm.value)
                    });
                }
            }
            Expr::When(when) => {
                self.given(&when.given);
                for branch in &when.branches {
                    if let Some(condition) = &branch.condition {
                        self.expression(condition);
                    }
                    self.block(&branch.block);
                }
                self.finally(&when.finally);
            }
            Expr::Closure(closure) => self.closure(closure),
            Expr::This { .. }
            | Expr::Identifier { .. }
            | Expr::String { .. }
            | Expr::Int { .. }
            | Expr::Float { .. }
            | Expr::Bool { .. }
            | Expr::Null { .. }
            | Expr::StaticMember { .. } => {}
        }
    }

    fn closure(&mut self, closure: &'a ast::ClosureExpression) {
        for capture in closure.captures.iter().flat_map(|clause| &clause.captures) {
            self.variable(&capture.name);
        }
        match &closure.body {
            ast::ClosureBody::Expression { expression, .. } => self.expression(expression),
            ast::ClosureBody::Block(block) => self.block(block),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The statements of `body` that ask still finds a use of `$value` from.
    fn used_from(body: &str) -> Vec<usize> {
        let source = format!("function f(): void {{ {body} }}");
        let program = crate::parse_source("later.doria", source).unwrap();
        let ast::Item::Function(function) = &program.items[0] else {
            panic!("a function");
        };
        let body = function.body.as_block().expect("a block body");
        let mut later = LaterUses::new(body);
        (0..body.statements.len())
            .filter(|position| later.contain(*position, "value"))
            .collect()
    }

    #[test]
    fn a_use_counts_for_every_statement_before_it() {
        assert_eq!(used_from("let $a = 1; echo $value; echo $a;"), [0, 1]);
        assert_eq!(used_from("echo $value; echo 1; echo $value;"), [0, 1, 2]);
        assert_eq!(used_from("echo 1;"), [0; 0]);
    }

    #[test]
    fn another_declaration_ends_the_search() {
        assert_eq!(used_from("echo 1; let $value = 1; echo $value;"), [2]);
        assert_eq!(
            used_from("echo 1; let $value = $value + 1; echo 2;"),
            [0, 1]
        );
    }

    #[test]
    fn inner_declarations_hide_the_variable_only_where_they_apply() {
        for hidden in [
            "if (true) { let $value = 1; echo $value; }",
            "foreach ([1] as $value) { echo $value; }",
            "for (let writable $value = 0; $value < 3; $value++) { echo $value; }",
            "try { echo 1; } catch (Error $value) { echo $value->message; }",
        ] {
            assert_eq!(used_from(hidden), [0; 0], "{hidden}");
        }
        for used in [
            "if (true) { let $value = 1; } else { echo $value; }",
            "if (true) { { let $value = 1; } echo $value; }",
            "foreach ([$value] as $value) { echo 1; }",
            "for (let writable $value = $value; 1 < 3; ) { echo 1; }",
            "try { echo $value; } catch (Error $value) { echo 1; }",
            "try { echo 1; } catch (Error $value) { echo 1; } finally { echo $value; }",
        ] {
            assert_eq!(used_from(used), [0], "{used}");
        }
    }
}
