//! The structured shape of a function's control-flow graph.
//!
//! MIR lowering records one construct for every place where control flow
//! chooses, repeats or reconverges, and one exit for every structured
//! `break`, `continue`, `return`, `when` result, normal completion and
//! checked error it routes. MIR validation walks the graph through this
//! plan and requires the walk to reach each reachable block exactly once and
//! to account for every edge, so the plan describes the whole graph.
//!
//! A backend that emits structured code reads the plan: PHP output renders
//! each construct as the matching PHP statement (Decision 0148, Amendment:
//! PHP Output From Validated MIR, "MIR records all structure"). No backend
//! recovers structure from the graph's shape. Cranelift, LLVM and the
//! interpreter execute the graph and do not read the plan.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::{BlockId, ConstantExpression, FinalizerRegionId, LocalId, StructuredExitKind};
use crate::class_layout::PropertyId;
use crate::source::Span;

/// Index of a construct in its function's [`StructurePlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StructureId(pub usize);

/// Every construct and structured exit of one function.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct StructurePlan {
    pub constructs: Vec<StructureConstruct>,
    pub exits: Vec<StructureExit>,
    /// The block that passes a checked Error to the caller, shared by every
    /// error route that leaves the function.
    pub error_exit: Option<BlockId>,
    /// Blocks that release what a function owns on the way to a checked
    /// Error's handler. Each releases one owner and goes on to the next, so
    /// every failure between two declarations joins the same chain.
    pub releases: BTreeSet<BlockId>,
    /// Further dispatchers of a `try` statement, each with the statement's
    /// own. One tests only the `catch` clauses that the Errors arriving there
    /// can match, so an Error continues exactly where the statement's own
    /// dispatcher would send it. Structured output has one `catch` for the
    /// whole body and writes the statement's own dispatcher.
    #[serde(with = "crate::map_entries")]
    pub arrivals: BTreeMap<BlockId, BlockId>,
    /// Compiler values that each hold one operand of a single source
    /// expression and that only that expression reads (Decision 0148,
    /// Amendment: Readable Facts In MIR): the displayed parts of a string
    /// interpolation, concatenation or format, the old value a compound
    /// assignment reads, the value of a call, the value of `&&`, `||` or
    /// `!`, and the operand and value of `??` and of a null-safe call. MIR
    /// evaluates each part ahead of the expression; PHP output writes the
    /// part where the expression reads it when nothing runs in between.
    pub expression_parts: BTreeSet<LocalId>,
    /// The properties a constructor phase initializes with a default the
    /// source writes as a constant expression, with that expression
    /// (Decision 0148, Amendment: Readable Facts In MIR). Each one's
    /// initialization in the phase writes the expression's value and runs
    /// nothing else; output that declares the default leaves it out.
    #[serde(with = "crate::map_entries")]
    pub property_defaults: BTreeMap<PropertyId, ConstantExpression>,
}

impl StructurePlan {
    pub fn construct(&self, id: StructureId) -> &StructureConstruct {
        &self.constructs[id.0]
    }

    /// The `try` statement's own dispatcher when `block` is one of its
    /// dispatchers, otherwise `block`.
    pub fn handler(&self, block: BlockId) -> BlockId {
        self.arrivals.get(&block).copied().unwrap_or(block)
    }

    pub fn is_empty(&self) -> bool {
        self.constructs.is_empty()
            && self.exits.is_empty()
            && self.error_exit.is_none()
            && self.releases.is_empty()
            && self.arrivals.is_empty()
            && self.expression_parts.is_empty()
            && self.property_defaults.is_empty()
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StructureConstruct {
    pub origin: StructureOrigin,
    /// The source expression or statement the construct carries out.
    pub span: Span,
    pub shape: StructureShape,
}

/// How a construct arranges its blocks.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum StructureShape {
    /// A two-way choice. `condition` decides; control continues at
    /// `then_entry` when it holds and at `else_entry` otherwise. Both arms
    /// continue at `merge`, which is absent when neither arm falls through.
    /// An arm whose entry is `merge` is empty. An arm whose entry is the exit,
    /// header or latch of an enclosing loop leaves or repeats that loop. An
    /// arm may also end where an enclosing construct continues, when no
    /// code of this construct's own follows (an `if` nested last in an
    /// arm of another).
    Conditional {
        condition: StructureCondition,
        then_entry: BlockId,
        else_entry: BlockId,
        merge: Option<BlockId>,
    },
    /// A loop. Every iteration starts at `header`. `latch`, when present,
    /// runs at the end of every iteration and is where `continue` goes (the
    /// `for` update, the `do ... while` condition, the step to the next
    /// element); without one, `continue` goes to `header`. `break` and the
    /// failing loop condition go to `exit`, which is absent when nothing
    /// leaves the loop.
    Loop {
        header: BlockId,
        latch: Option<BlockId>,
        exit: Option<BlockId>,
    },
    /// A multi-way choice: the terminator of `decision` selects one of its
    /// targets, and each target continues at `merge`.
    Switch {
        decision: BlockId,
        merge: Option<BlockId>,
    },
    /// `try` with its `catch` clauses. The protected body starts at `body`.
    /// Every checked Error raised inside it goes to `dispatcher`, whose
    /// conditionals select a catch clause or route the Error outward. The
    /// body and the clauses continue at `merge`.
    Try {
        body: BlockId,
        dispatcher: BlockId,
        merge: Option<BlockId>,
    },
    /// A source `finally`. The protected code starts at `protected`. Every
    /// exit that crosses the finalizer, including normal completion, records
    /// its pending exit and goes to `body`; the finalizer body continues at
    /// `completion`, whose dispatch resumes the pending exit. Code after the
    /// construct continues at `merge`.
    Finalizer {
        region: FinalizerRegionId,
        protected: BlockId,
        body: BlockId,
        completion: BlockId,
        merge: Option<BlockId>,
    },
    /// A region with early outcomes. The code from `body` leaves the region
    /// by reaching one of `outcomes` from any depth, without crossing a
    /// loop, `try` or finalizer of its own, or by reaching `merge`. Each
    /// outcome then runs from its block and continues at `merge`. A checked
    /// `expect(...)` decides its success or failure this way when the
    /// decision is spread over several tests. Without outcomes the region
    /// only bounds its body: a `when` expression, whose results leave for
    /// its merge from any depth.
    Labeled {
        body: BlockId,
        outcomes: Vec<BlockId>,
        merge: Option<BlockId>,
    },
    /// Selection of a pending case by `discriminator`. `tests` is the chain
    /// of blocks comparing the discriminator; the first starts the dispatch
    /// and each case runs from its entry to an exit or to `merge`. A
    /// finalizer resumes its pending exit this way, each case with an exit
    /// of its own. A finalizer that raises an Error destroys the pending
    /// exit's payload this way, and the Error goes outward from `merge`.
    Dispatch {
        discriminator: LocalId,
        tests: Vec<BlockId>,
        cases: Vec<BlockId>,
        merge: Option<BlockId>,
    },
}

/// The decision of a conditional, as the source spells it.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum StructureCondition {
    /// One test. Its evaluation starts in `entry` and continues through
    /// straight-line blocks to `decision`, whose `Branch` (or, for a constant
    /// test, `Jump`) chooses.
    Test {
        entry: BlockId,
        decision: BlockId,
    },
    Not(Box<StructureCondition>),
    And(Box<StructureCondition>, Box<StructureCondition>),
    Or(Box<StructureCondition>, Box<StructureCondition>),
}

impl StructureCondition {
    /// The block where the condition's evaluation starts.
    pub fn entry(&self) -> BlockId {
        match self {
            Self::Test { entry, .. } => *entry,
            Self::Not(inner) => inner.entry(),
            Self::And(left, _) | Self::Or(left, _) => left.entry(),
        }
    }

    pub fn test(entry: BlockId, decision: BlockId) -> Self {
        Self::Test { entry, decision }
    }

    /// Every test, in evaluation order.
    pub fn tests(&self) -> Vec<(BlockId, BlockId)> {
        let mut tests = Vec::new();
        self.collect_tests(&mut tests);
        tests
    }

    fn collect_tests(&self, tests: &mut Vec<(BlockId, BlockId)>) {
        match self {
            Self::Test { entry, decision } => tests.push((*entry, *decision)),
            Self::Not(inner) => inner.collect_tests(tests),
            Self::And(left, right) | Self::Or(left, right) => {
                left.collect_tests(tests);
                right.collect_tests(tests);
            }
        }
    }
}

/// One structured exit: the block `source` leaves the constructs around it.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructureExit {
    pub source: BlockId,
    pub kind: StructuredExitKind,
    /// The exit crosses a finalizer: `source` records the pending exit and
    /// goes to that finalizer's body.
    pub through_finalizer: Option<FinalizerRegionId>,
}

/// The source construct or compiler operation a construct carries out.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StructureOrigin {
    /// One `if` or `else if` test.
    If,
    /// The predicates of a `given` prelude, gating `if`, `when` or `while`.
    Given,
    /// One `when` branch test.
    When,
    /// One `match` arm: its pattern test and guard.
    Match,
    /// `??`.
    Coalesce,
    /// A null-safe access or call (`?->`).
    NullSafe,
    /// `&&`, `||` or `!` producing a `bool` value.
    Logical,
    While,
    DoWhile,
    For,
    Foreach,
    Try,
    /// The test selecting one `catch` clause.
    Catch,
    /// The rest of a constructor once its parent constructor completes: a
    /// checked Error raised there destroys the completed ancestry before it
    /// leaves the constructor.
    ConstructorPhase,
    Finally,
    /// A compiler-known expectation (`expect(...)`).
    Assertion,
    /// Control flow the compiler generates to carry out one operation.
    Operation(StructureOperation),
}

/// Compiler operations that lower to their own control flow.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StructureOperation {
    /// Building a collection from a source (`fill`, `from`).
    CollectionBuild,
    /// Duplicating a collection element.
    ElementDuplication,
    /// `map`, `filter` or `reduce` over a list.
    ListAlgorithm,
    /// A core value contract (equality, hash, comparison, display).
    CoreValue,
    /// A collection lookup, search or element check.
    CollectionAccess,
    /// Ordered-collection maintenance (sorted insertion, heap order).
    OrderedCollection,
    /// Comparing or selecting payload enum cases.
    EnumCase,
    /// A typed array region or byte region operation.
    Region,
    /// A conversion or check the compiler expands inline.
    Check,
}

impl fmt::Display for StructurePlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return Ok(());
        }
        writeln!(formatter, "structure:")?;
        for (index, construct) in self.constructs.iter().enumerate() {
            writeln!(
                formatter,
                "    s{index} {:?} {}",
                construct.origin, construct.shape
            )?;
        }
        for exit in &self.exits {
            write!(formatter, "    exit block{} {:?}", exit.source.0, exit.kind)?;
            if let Some(region) = exit.through_finalizer {
                write!(formatter, " through finalizer#{}", region.0)?;
            }
            writeln!(formatter)?;
        }
        if let Some(block) = self.error_exit {
            writeln!(formatter, "    error exit block{}", block.0)?;
        }
        if !self.releases.is_empty() {
            let blocks = self
                .releases
                .iter()
                .map(|block| format!("block{}", block.0))
                .collect::<Vec<_>>();
            writeln!(formatter, "    releases {}", blocks.join(" "))?;
        }
        for (arrival, dispatcher) in &self.arrivals {
            writeln!(
                formatter,
                "    arrival block{} of dispatcher block{}",
                arrival.0, dispatcher.0
            )?;
        }
        if !self.expression_parts.is_empty() {
            let parts = self
                .expression_parts
                .iter()
                .map(|local| format!("local{}", local.0))
                .collect::<Vec<_>>();
            writeln!(formatter, "    expression parts {}", parts.join(" "))?;
        }
        for (property, value) in &self.property_defaults {
            writeln!(
                formatter,
                "    property default class#{} property{} = {value}",
                property.class.0, property.index
            )?;
        }
        Ok(())
    }
}

fn block_list(blocks: &[BlockId]) -> String {
    blocks
        .iter()
        .map(|block| format!("block{}", block.0))
        .collect::<Vec<_>>()
        .join(", ")
}

fn optional_block(block: Option<BlockId>) -> String {
    block.map_or_else(|| "none".to_string(), |block| format!("block{}", block.0))
}

impl fmt::Display for StructureShape {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conditional {
                condition,
                then_entry,
                else_entry,
                merge,
            } => write!(
                formatter,
                "if {condition} then block{} else block{} merge {}",
                then_entry.0,
                else_entry.0,
                optional_block(*merge)
            ),
            Self::Loop {
                header,
                latch,
                exit,
            } => write!(
                formatter,
                "loop header block{} latch {} exit {}",
                header.0,
                optional_block(*latch),
                optional_block(*exit)
            ),
            Self::Switch { decision, merge } => write!(
                formatter,
                "switch block{} merge {}",
                decision.0,
                optional_block(*merge)
            ),
            Self::Try {
                body,
                dispatcher,
                merge,
            } => write!(
                formatter,
                "try block{} dispatcher block{} merge {}",
                body.0,
                dispatcher.0,
                optional_block(*merge)
            ),
            Self::Finalizer {
                region,
                protected,
                body,
                completion,
                merge,
            } => write!(
                formatter,
                "finally#{} protected block{} body block{} completion block{} merge {}",
                region.0,
                protected.0,
                body.0,
                completion.0,
                optional_block(*merge)
            ),
            Self::Labeled {
                body,
                outcomes,
                merge,
            } => write!(
                formatter,
                "labeled block{} outcomes [{}] merge {}",
                body.0,
                block_list(outcomes),
                optional_block(*merge)
            ),
            Self::Dispatch {
                discriminator,
                tests,
                cases,
                merge,
            } => write!(
                formatter,
                "dispatch local{} tests [{}] cases [{}] merge {}",
                discriminator.0,
                block_list(tests),
                block_list(cases),
                optional_block(*merge)
            ),
        }
    }
}

impl fmt::Display for StructureCondition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Test { entry, decision } if entry == decision => {
                write!(formatter, "block{}", decision.0)
            }
            Self::Test { entry, decision } => {
                write!(formatter, "block{}..block{}", entry.0, decision.0)
            }
            Self::Not(inner) => write!(formatter, "!({inner})"),
            Self::And(left, right) => write!(formatter, "({left} && {right})"),
            Self::Or(left, right) => write!(formatter, "({left} || {right})"),
        }
    }
}
