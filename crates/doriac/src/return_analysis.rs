use crate::ast::{Block, ElseBranch, Expr, FunctionDecl, Stmt};
use crate::collections::HashSet;
use crate::control_flow::{
    build_function_cfg, build_function_cfg_with_given, build_function_cfg_with_given_and_terminals,
    ControlFlowGraph, GivenSemanticInfoMap, Node, NodeAction,
};
use crate::dataflow::{solve_forward, ForwardAnalysis};

#[derive(Debug, Clone, PartialEq)]
pub struct ReturnAnalysis<'a> {
    pub graph: ControlFlowGraph<'a>,
    pub fallthrough_reachable: bool,
    reachable: Vec<bool>,
}

impl<'a> ReturnAnalysis<'a> {
    pub fn value_returns(&self) -> impl Iterator<Item = &'a Expr> + '_ {
        self.graph
            .nodes
            .iter()
            .filter_map(|node| match node.action {
                NodeAction::Statement(Stmt::Return {
                    expr: Some(value), ..
                }) if self.reachable[node.id.0] => Some(value),
                _ => None,
            })
    }
}

pub fn analyze(function: &FunctionDecl) -> Option<ReturnAnalysis<'_>> {
    Some(analyze_block(function.body.as_block()?, function.span))
}

pub fn analyze_with_given<'a>(
    function: &'a FunctionDecl,
    given_preludes: &GivenSemanticInfoMap,
) -> Option<ReturnAnalysis<'a>> {
    Some(analyze_block_with_given(
        function.body.as_block()?,
        function.span,
        given_preludes,
    ))
}

pub fn analyze_block(block: &Block, owner_span: crate::source::Span) -> ReturnAnalysis<'_> {
    let graph = build_function_cfg(block, owner_span);
    analyze_graph(graph)
}

pub fn analyze_block_with_given<'a>(
    block: &'a Block,
    owner_span: crate::source::Span,
    given_preludes: &GivenSemanticInfoMap,
) -> ReturnAnalysis<'a> {
    let graph = build_function_cfg_with_given(block, owner_span, given_preludes);
    analyze_graph(graph)
}

pub fn analyze_block_with_given_and_terminals<'a>(
    block: &'a Block,
    owner_span: crate::source::Span,
    given_preludes: &GivenSemanticInfoMap,
    terminal_expression_spans: &HashSet<crate::source::Span>,
) -> ReturnAnalysis<'a> {
    analyze_graph(build_function_cfg_with_given_and_terminals(
        block,
        owner_span,
        given_preludes,
        terminal_expression_spans,
    ))
}

fn analyze_graph(graph: ControlFlowGraph<'_>) -> ReturnAnalysis<'_> {
    let result = solve_forward(&graph, &Reachability);
    let fallthrough_reachable = result.inputs[graph.fallthrough_exit.0];
    ReturnAnalysis {
        graph,
        fallthrough_reachable,
        reachable: result.inputs,
    }
}

pub fn statement_falls_through(statement: &Stmt) -> bool {
    let span = statement_span(statement);
    analyze_block(
        &Block {
            statements: vec![statement.clone()],
            span,
        },
        span,
    )
    .fallthrough_reachable
}

pub fn block_falls_through(block: &Block) -> bool {
    analyze_block(block, block.span).fallthrough_reachable
}

pub fn else_branch_falls_through(branch: &ElseBranch) -> bool {
    match branch {
        ElseBranch::If(if_stmt) => statement_falls_through(&Stmt::If((**if_stmt).clone())),
        ElseBranch::Block(block) => block_falls_through(block),
    }
}

pub(crate) fn statement_span(statement: &Stmt) -> crate::source::Span {
    match statement {
        Stmt::Block(block) => block.span,
        Stmt::Unsafe(statement) => statement.span,
        Stmt::VarDecl(decl) => decl.span,
        Stmt::Assignment(assignment) => assignment.span,
        Stmt::Echo { span, .. } | Stmt::Return { span, .. } | Stmt::Expr { span, .. } => *span,
        Stmt::If(if_stmt) => if_stmt.span,
        Stmt::While(while_stmt) => while_stmt.span,
        Stmt::DoWhile(do_while) => do_while.span,
        Stmt::For(for_stmt) => for_stmt.span,
        Stmt::Break { span } | Stmt::Continue { span } => *span,
        Stmt::Foreach(foreach) => foreach.span,
        Stmt::Increment(increment) => increment.span,
        Stmt::Throw(statement) => statement.span,
        Stmt::Try(statement) => statement.span,
    }
}

struct Reachability;

impl ForwardAnalysis for Reachability {
    type State = bool;

    fn bottom(&self) -> Self::State {
        false
    }

    fn entry_state(&self) -> Self::State {
        true
    }

    fn transfer(&self, _node: &Node<'_>, input: &Self::State) -> Self::State {
        *input
    }

    fn join(&self, state: &mut Self::State, incoming: &Self::State) -> bool {
        let joined = *state || *incoming;
        let changed = joined != *state;
        *state = joined;
        changed
    }
}
