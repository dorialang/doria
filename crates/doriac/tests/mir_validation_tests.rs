use doriac::class_layout::{compute_class_layout, ClassId, FieldType, PropertyId};
use doriac::enums::{EnumBackingType, EnumBackingValue, EnumCaseId, EnumId, EnumValue};
use doriac::format_string::{FormatConversion, FormatPiece, FormatSpec};
use doriac::mir::{
    self, BasicBlock, BlockId, BoolExpression, Class, ClassExpression, CollectionComparator,
    CollectionExpression, CollectionKind, CollectionMembershipOp, CollectionType, CollectionTypeId,
    EnumExpression, FloatBinaryOp, FloatExpression, FormatArgument, FormatExpression, Function,
    FunctionId, FunctionParameterMode, IntegerExpression, Local, LocalId, MixedExpression,
    NullableClassExpression, NullableScalarExpression, NullableSharedReferenceExpression,
    NullableStringExpression, Operand, Program, Property, PropertyValue, PropertyValueSource,
    ReturnType, Rvalue, ScalarType, ScalarValue, SharedReferenceExpression, Statement, StaticId,
    StaticProperty, StaticValue, StringExpression, StringIntrinsicCall, StringIntrinsicKind,
    Terminator, Type, ValueExpression, WeakReferenceExpression,
};
use doriac::numeric::{FloatType, FloatValue, IntegerType, IntegerValue};

/// The structure plan of a function whose block `decision` chooses between
/// `then_block` and `else_block`, which continue at `merge`.
fn conditional_plan(
    decision: usize,
    then_block: usize,
    else_block: usize,
    merge: Option<usize>,
) -> mir::StructurePlan {
    mir::StructurePlan {
        constructs: vec![mir::StructureConstruct {
            origin: mir::StructureOrigin::If,
            span: Default::default(),
            shape: mir::StructureShape::Conditional {
                condition: mir::StructureCondition::test(BlockId(decision), BlockId(decision)),
                then_entry: BlockId(then_block),
                else_entry: BlockId(else_block),
                merge: merge.map(BlockId),
            },
        }],
        ..Default::default()
    }
}

fn first_payload_binding<'a>(program: &'a mut Program, function_name: &str) -> &'a mut Statement {
    program
        .functions
        .iter_mut()
        .find(|function| function.name == function_name)
        .expect("function should exist")
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find(|statement| matches!(statement, Statement::BindPayloadEnumFields { .. }))
        .expect("payload binding should exist")
}

fn assert_malformed(program: &Program, expected: &str) {
    let error = doriac::mir_validation::validate_program(program)
        .expect_err("malformed MIR must stop before backend execution");
    assert!(
        error.message.contains(expected),
        "expected {expected:?}, got {:?}",
        error.message
    );
}

#[test]
fn pending_once_callees_require_cleanup_and_consuming_invocation() {
    let source = include_str!("fixtures/once_callable_argument_failure.doria");
    let program = doriac::lower_source_to_mir("pending-once-cleanup.doria", source).unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let main = program
        .functions
        .iter()
        .find(|function| function.name == "main")
        .unwrap();
    let callee = main
        .blocks
        .iter()
        .find_map(|block| match &block.terminator {
            Terminator::IndirectCall {
                callee,
                invocation_mode: mir::FunctionInvocationMode::Once,
                ..
            }
            | Terminator::CheckedIndirectCall {
                callee,
                invocation_mode: mir::FunctionInvocationMode::Once,
                ..
            } => match callee {
                mir::IndirectCallee::Closure(mir::FunctionExpression::Local {
                    local,
                    transfer: true,
                    ..
                }) => Some(*local),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    let mut missing_cleanup = program.clone();
    let function = &mut missing_cleanup.functions[main.id.0];
    let drops = function.blocks.iter().flat_map(|block| &block.statements).filter(|statement| matches!(statement, Statement::DropFunction { local, .. } if *local == callee)).count();
    assert!(drops > 0, "pending callee needs guarded cleanup");
    for block in &mut function.blocks {
        block.statements.retain(|statement| !matches!(statement, Statement::DropFunction { local, .. } if *local == callee));
    }
    assert_malformed(
        &missing_cleanup,
        "pending once-call carrier is not consumed or released before exit",
    );
    let mut borrowed_invocation = program.clone();
    for block in &mut borrowed_invocation.functions[main.id.0].blocks {
        if let Terminator::IndirectCall {
            callee:
                mir::IndirectCallee::Closure(mir::FunctionExpression::Local {
                    local, transfer, ..
                }),
            ..
        }
        | Terminator::CheckedIndirectCall {
            callee:
                mir::IndirectCallee::Closure(mir::FunctionExpression::Local {
                    local, transfer, ..
                }),
            ..
        } = &mut block.terminator
        {
            if *local == callee {
                *transfer = false;
            }
        }
    }
    assert_malformed(
        &borrowed_invocation,
        "once indirect call does not consume its function carrier",
    );
    let mut borrowed_acquisition = program.clone();
    let assignment = borrowed_acquisition.functions[main.id.0].blocks.iter_mut()
        .flat_map(|block| &mut block.statements)
        .find(|statement| matches!(statement, Statement::AssignLocal { target, .. } if *target == callee))
        .unwrap();
    let Statement::AssignLocal {
        value: Rvalue::Function(mir::FunctionExpression::Local { transfer, .. }),
        ..
    } = assignment
    else {
        panic!("pending carrier should stage a local move");
    };
    *transfer = false;
    assert_malformed(&borrowed_acquisition, "has inconsistent ownership");
}

#[test]
fn mixed_numeric_replacement_requires_dominating_exact_payload_proof() {
    let program = doriac::lower_source_to_mir(
        "mixed-numeric-place.doria",
        r#"
function bump(writable mixed $value): void {
    if ($value is int) { $value += 2; }
}
function main(): void { writable mixed $value = 7; bump($value); }
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    for wrong_tag in [false, true] {
        let mut corrupt = program.clone();
        let function = corrupt
            .functions
            .iter_mut()
            .find(|f| f.name == "bump")
            .unwrap();
        let condition = function
            .blocks
            .iter_mut()
            .find_map(|block| match &mut block.terminator {
                Terminator::Branch { condition, .. }
                    if matches!(condition, BoolExpression::MixedIs { .. }) =>
                {
                    Some(condition)
                }
                _ => None,
            })
            .unwrap();
        if wrong_tag {
            let BoolExpression::MixedIs { tag, .. } = condition else {
                unreachable!()
            };
            *tag = mir::MixedTag::String;
        } else {
            *condition = BoolExpression::Use {
                operand: Operand::Scalar(ScalarValue::Bool(true)),
            };
        }
        assert_malformed(&corrupt, "without a dominating exact `is` proof");
    }
}

#[test]
fn managed_copy_iteration_requires_owned_returns_and_exact_result_provenance() {
    let program = doriac::lower_source_to_mir(
        "managed-copy-iteration.doria",
        r#"
use Doria\Std\Concurrency\{CancellationSource, CancellationToken};
function visit(Iterable<CancellationToken> $tokens, CancellationToken $other): void {
    foreach ($tokens as CancellationToken $value) {}
}
function main(): void {
    let $source = new CancellationSource();
    let $token = $source->token;
    List<CancellationToken> $tokens = [$token];
    let $filtered = $tokens->filter(function(CancellationToken $value): bool { return true; });
    visit($tokens, $token);
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let mut borrowed_return = program.clone();
    let adapter = borrowed_return
        .functions
        .iter_mut()
        .find(|function| {
            function.name.starts_with("<collection#") && function.name.ends_with("::getCurrent")
        })
        .unwrap();
    let Terminator::Return(Rvalue::Value(ValueExpression::Inline(
        mir::InlineValueExpression::Use { mode, .. },
    ))) = &mut adapter.blocks[0].terminator
    else {
        panic!("managed Copy iterator must return an explicit claim");
    };
    *mode = mir::InlineValueUseMode::Borrow;
    assert_malformed(
        &borrowed_return,
        "owning inline Copy destination receives a borrowed claim",
    );

    let mut wrong_result = program.clone();
    let function = wrong_result
        .functions
        .iter_mut()
        .find(|function| function.name == "visit")
        .unwrap();
    let plan = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::PublicForeach(plan)) => {
                Some(plan.as_ref().clone())
            }
            _ => None,
        })
        .unwrap();
    let other = function.params[1];
    let statement = function.blocks[plan.calls[2].success.0].statements.iter_mut().find(|statement| {
        matches!(statement, Statement::AssignLocal { target, .. } if *target == plan.value_binding)
    }).unwrap();
    let Statement::AssignLocal {
        value:
            Rvalue::Value(ValueExpression::Inline(mir::InlineValueExpression::Use { operand, .. })),
        ..
    } = statement
    else {
        panic!("managed Copy binding must copy the current result");
    };
    *operand = Operand::Local(other);
    assert_malformed(
        &wrong_result,
        "public foreach lost its cursor or current element result",
    );

    let mut borrowed_filter = program.clone();
    let value = borrowed_filter.functions[borrowed_filter.entry.0]
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::CollectionAdd {
                value:
                    Rvalue::Value(ValueExpression::Inline(mir::InlineValueExpression::Use {
                        mode, ..
                    })),
                ..
            } => Some(mode),
            _ => None,
        })
        .unwrap();
    *value = mir::InlineValueUseMode::Borrow;
    assert_malformed(
        &borrowed_filter,
        "owning inline Copy destination receives a borrowed claim",
    );
}

#[test]
fn repeated_managed_copy_pattern_bindings_reinitialize_but_do_not_revive_dropped_claims() {
    let program = doriac::lower_source_to_mir(
        "managed-copy-pattern-loop.doria",
        r#"
use Doria\Std\Concurrency\{CancellationSource, CancellationToken};
enum Held { case Token(?CancellationToken $token); }
function inspect(?CancellationToken $token): void {}
function visit(Iterable<Held> $tokens): void {
    foreach ($tokens as Held $value) {
        let $selected = match ($value) { Held::Token($item) => $item, };
    }
}
function main(): void {
    let $source = new CancellationSource();
    List<Held> $tokens = [Held::Token($source->token); 2];
    visit($tokens);
    inspect(null);
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let mut invalid = program.clone();
    let inspect = invalid
        .functions
        .iter()
        .find(|function| function.name == "inspect")
        .unwrap()
        .id;
    let function = invalid
        .functions
        .iter_mut()
        .find(|function| function.name == "visit")
        .unwrap();
    let binding = function
        .locals
        .iter()
        .find(|local| local.name == "item")
        .unwrap()
        .id;
    let block = function
        .blocks
        .iter_mut()
        .find(|block| {
            block.statements.iter().any(|statement| {
        matches!(statement, Statement::DropInlineValue { local, .. } if *local == binding)
    })
        })
        .unwrap();
    let copy = block.statements.iter().find_map(|statement| {
        let Statement::AssignLocal { value: Rvalue::NullableScalar(NullableScalarExpression::InlineClaim { value, .. }), .. } = statement else {
            return None;
        };
        matches!(value.as_ref(), NullableScalarExpression::Local { local, .. } if *local == binding).then(|| Rvalue::NullableScalar(value.as_ref().clone()))
    }).unwrap();
    let drop = block.statements.iter().position(|statement| {
        matches!(statement, Statement::DropInlineValue { local, .. } if *local == binding)
    }).unwrap();
    block.statements.insert(
        drop + 1,
        Statement::CallVoid {
            function: inspect,
            args: vec![copy],
            span: doriac::source::Span::new(0, 0),
        },
    );
    assert_malformed(&invalid, "after its ownership ended");
}

#[test]
fn owned_callback_retention_bound_preserves_independent_body_proofs() {
    let program = doriac::lower_source_to_mir(
        "owned-callback-bound.doria",
        r#"
class Cursor implements Iterator<int> {
    function __construct(borrow List<int> $source) {}
    function hasCurrent(): bool { return true; }
    function getCurrent(): int { return $this->source[0]; }
    writable function advance(): void {}
}
function main(): void {
    writable List<int> $source = [7];
    {
        function(take Cursor): ?Cursor $forward = function(take Cursor $value): ?Cursor { return $value; };
        let $cursor = $forward(new Cursor($source));
        if ($cursor != null) { echo $cursor->getCurrent(); }
    }
    function(take Cursor): ?Cursor $discard = function(take Cursor $value): ?Cursor { return null; };
    let $absent = $discard(new Cursor($source));
    $source->add(8);
    echo $absent == null;
}
"#,
    ).unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let mut missing_loan = program.clone();
    let entry = missing_loan.closure_descriptors[0].entry_function;
    let plan = missing_loan.functions[entry.0]
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => Some(plan),
            _ => None,
        })
        .unwrap();
    assert!(!plan.returns.is_empty());
    plan.returns.clear();
    assert_malformed(&missing_loan, "retained source loan");

    let mut borrowed_alias = program.clone();
    let descriptor = &borrowed_alias.closure_descriptors[1];
    let entry = descriptor.entry_function;
    let signature = descriptor.function_type;
    borrowed_alias.functions[entry.0]
        .return_borrow
        .as_mut()
        .unwrap()
        .kind = mir::ReturnBorrowKind::Value;
    borrowed_alias.function_types[signature.0]
        .return_borrow
        .as_mut()
        .unwrap()
        .kind = mir::ReturnBorrowKind::Value;
    assert_malformed(
        &borrowed_alias,
        "result ownership disagrees with its returned-borrow contract",
    );
}

#[test]
fn diagnostic_frames_preserve_authored_calls_and_reject_forged_adapter_origins() {
    let source = r#"
interface Runner { function run(): void; }
class Task implements Runner { function run(): void { panic("task"); } }
function forward(Runner $runner): void { $runner->run(); }
function main(): void { let $task = new Task(); forward($task); }
"#;
    let program = doriac::lower_source_to_mir("diagnostic-adapter.doria", source).unwrap();
    let main = program.selected_entry.unwrap();
    let (adapter, target) = program
        .functions
        .iter()
        .find_map(|function| match function.diagnostic_frame {
            mir::DiagnosticFrame::Forwarded(target) => Some((function.id, target)),
            _ => None,
        })
        .expect("interface dispatch must identify its authored implementation");
    assert!(program.functions[main.0].owns_diagnostic_frame());
    assert!(program.functions[target.0].owns_diagnostic_frame());
    doriac::mir_validation::validate_program(&program).unwrap();

    let mut hidden_entry = program.clone();
    hidden_entry.functions[main.0].diagnostic_frame = mir::DiagnosticFrame::Caller;
    assert_malformed(&hidden_entry, "authored entry or closure cannot forward");

    let mut wrong_target = program.clone();
    wrong_target.functions[adapter.0].diagnostic_frame = mir::DiagnosticFrame::Forwarded(main);
    assert_malformed(&wrong_target, "authored dispatch implementation");

    let mut hidden_method = program;
    hidden_method.functions[target.0].diagnostic_frame = mir::DiagnosticFrame::Caller;
    assert_malformed(&hidden_method, "collection interface entry");
}

#[test]
fn diagnostic_sites_require_active_sources_and_valid_utf8_offsets() {
    let source = "function main(): void { echo \"\u{00e9}\"; }";
    let program = doriac::lower_source_to_mir("diagnostic-site.doria", source).unwrap();
    let main = program.selected_entry.unwrap();
    let entry = program.functions[main.0].entry_block;
    let text = source.find('\u{00e9}').unwrap();
    for (span, expected) in [
        (
            doriac::source::Span::in_source(doriac::source::SourceId(12345), 0, 0),
            "missing source",
        ),
        (doriac::source::Span::new(2, 1), "invalid source offsets"),
        (
            doriac::source::Span::new(0, source.len() + 1),
            "invalid source offsets",
        ),
        (
            doriac::source::Span::new(text + 1, text + 2),
            "invalid source offsets",
        ),
    ] {
        let mut forged = program.clone();
        forged.functions[main.0].blocks[entry.0]
            .statements
            .insert(0, Statement::SetDiagnosticSite { span });
        assert_malformed(&forged, expected);
    }
    let mut inactive = program;
    inactive
        .sources
        .iter_mut()
        .find(|source| source.id == doriac::source::SourceId(0))
        .unwrap()
        .active = false;
    assert_malformed(&inactive, "inactive source");
}

#[test]
fn collection_call_results_cannot_escalate_readonly_loans() {
    for (collection, initializer) in [
        ("Bytes", "Bytes::allocate(1)"),
        ("List<int>", "[0]"),
        ("int[]", "[0]"),
    ] {
        for nullable in [false, true] {
            let ty = if nullable {
                format!("?{collection}")
            } else {
                collection.to_string()
            };
            let source = format!(
                "function same({ty} $source): {ty} {{ return $source; }} \
                 function receive({ty} $source): void {{}} \
                 function main(): void {{ writable {collection} $source = {initializer}; \
                 receive(same($source)); }}"
            );
            let mut program = doriac::lower_source_to_mir("collection-loan-access.doria", &source)
                .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
            let receive = program
                .functions
                .iter_mut()
                .find(|function| function.name == "receive")
                .unwrap();
            receive.parameter_modes[0] = FunctionParameterMode::Writable;
            receive.locals[receive.params[0].0].writable = true;
            assert_malformed(
                &program,
                if nullable {
                    "writable nullable collection borrow requires a writable source place"
                } else {
                    "writable collection borrow requires a writable source place"
                },
            );
        }
    }
}

#[test]
fn collection_call_results_cannot_overlap_writable_storage() {
    for (ty, initializer) in [
        ("Bytes", "Bytes::allocate(1)"),
        ("List<int>", "[0]"),
        ("int[]", "[0]"),
    ] {
        let source = format!(
            "function same(writable {ty} $source): {ty} {{ return $source; }} \
             function receive(writable {ty} $first, writable {ty} $second): void {{}} \
             function main(): void {{ writable {ty} $first = {initializer}; \
             writable {ty} $second = {initializer}; receive(same($first), same($second)); }}"
        );
        let mut program = doriac::lower_source_to_mir("collection-loan-overlap.doria", &source)
            .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
        let receive = program
            .functions
            .iter()
            .find(|function| function.name == "receive")
            .unwrap()
            .id;
        let args = program
            .functions
            .iter_mut()
            .flat_map(|function| &mut function.blocks)
            .flat_map(|block| &mut block.statements)
            .find_map(|statement| match statement {
                Statement::CallVoid { function, args, .. } if *function == receive => Some(args),
                _ => None,
            })
            .unwrap();
        args[1] = args[0].clone();
        assert_malformed(&program, "overlapping writable borrows");
    }
}

#[test]
fn writable_class_aliases_cannot_escalate_readonly_source_access() {
    for nullable in [false, true] {
        let ty = if nullable { "?Box" } else { "Box" };
        let source =
            format!("class Box {{}} function main(): void {{ writable {ty} $value = new Box(); }}");
        let mut program = doriac::lower_source_to_mir("class-alias-access.doria", &source).unwrap();
        let function = program
            .functions
            .iter_mut()
            .find(|f| f.name == "main")
            .unwrap();
        let owner = function
            .locals
            .iter()
            .find(|local| local.name == "value")
            .unwrap()
            .clone();
        let alias = LocalId(function.locals.len());
        function.locals.push(Local {
            id: alias,
            name: "alias".into(),
            owned: false,
            synthetic: true,
            binding: None,
            ..owner.clone()
        });
        let value = match owner.ty {
            Type::Class(class) => Rvalue::Class(ClassExpression::Local {
                class,
                local: owner.id,
                transfer: false,
            }),
            Type::NullableClass(class) => Rvalue::NullableClass(NullableClassExpression::Local {
                class,
                local: owner.id,
                transfer: false,
            }),
            _ => panic!("fixture must contain a class owner"),
        };
        let block = &mut function.blocks[0];
        let initialized = block.statements.iter().position(|statement| {
            matches!(statement, Statement::AssignLocal { target, .. } if *target == owner.id)
        }).unwrap();
        block.statements.insert(
            initialized + 1,
            Statement::AssignLocal {
                target: alias,
                value,
            },
        );
        doriac::mir_validation::validate_program(&program).unwrap();

        program
            .functions
            .iter_mut()
            .find(|f| f.name == "main")
            .unwrap()
            .locals[owner.id.0]
            .writable = false;
        assert_malformed(
            &program,
            if nullable {
                "requires a writable nullable class value"
            } else {
                "requires a writable class value"
            },
        );
    }
}

#[test]
fn core_collection_value_views_preserve_storage_capability_without_exposing_keys() {
    for (type_name, expected_kind, permits_writable_value) in [
        ("Dictionary<Key, Key>", CollectionKind::Dictionary, true),
        (
            "SortedDictionary<Key, Key>",
            CollectionKind::SortedDictionary,
            true,
        ),
        ("Set<Key>", CollectionKind::Set, false),
        ("SortedSet<Key>", CollectionKind::SortedSet, false),
        ("PriorityQueue<Key>", CollectionKind::PriorityQueue, false),
    ] {
        let source = format!(
            r#"
class Key implements Hashable, Equatable<Key>, Comparable<Key>
{{
    function hash(): uint64 {{ return 0; }}
    function equals(Key $other): bool {{ return true; }}
    function compare(Key $other): Ordering {{ return Ordering::Equal; }}
}}
function inspect(writable {type_name} $items): void {{}}
"#
        );
        let mut valid = doriac::lower_library_source_to_mir(
            "core-collection-view-capability.doria",
            source,
        )
        .expect(
            "compiler-known collection contracts should lower without invoking user comparisons",
        );
        let function_index = valid
            .functions
            .iter()
            .position(|function| function.name == "inspect")
            .expect("the collection-parameter fixture should be present");
        let function = &mut valid.functions[function_index];
        let collection = function.params[0];
        let Type::Collection(collection_type) = function.locals[collection.0].ty else {
            panic!("fixture parameter must be a concrete collection");
        };
        let definition = &valid.collection_types[collection_type.0];
        assert_eq!(definition.kind, expected_kind);
        assert!(definition.uses_core_operations());
        let position = LocalId(function.locals.len());
        function.locals.push(Local {
            id: position,
            name: "element_position".into(),
            ty: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
            writable: false,
            owned: false,
            synthetic: true,
            binding: None,
        });
        let target = LocalId(function.locals.len());
        function.locals.push(Local {
            id: target,
            name: "element_view".into(),
            ty: definition.value,
            writable: permits_writable_value,
            owned: false,
            synthetic: true,
            binding: None,
        });
        let entry = function.entry_block;
        function.blocks[entry.0].statements.extend([
            Statement::AssignLocal {
                target: position,
                value: Rvalue::Value(ValueExpression::Integer(IntegerExpression::constant(
                    IntegerValue::from_bits(IntegerType::Int64, 0),
                ))),
            },
            Statement::CoreCollection {
                collection,
                operation: mir::CoreCollectionOperation::ValueAt { position, target },
            },
        ]);
        doriac::mir_validation::validate_program(&valid)
            .expect("value-view capability must follow the established collection-family contract");

        if permits_writable_value {
            let mut readonly_source = valid.clone();
            let function = &mut readonly_source.functions[function_index];
            function.locals[collection.0].writable = false;
            function.parameter_modes[0] = FunctionParameterMode::Readonly;
            assert_malformed(
                &readonly_source,
                "core collection writable value view lacks a writable source or eligible collection family",
            );
            readonly_source.functions[function_index].locals[target.0].writable = false;
            doriac::mir_validation::validate_program(&readonly_source)
                .expect("a readonly dictionary source still permits a readonly value view");

            let mut writable_key = valid.clone();
            let function = &mut writable_key.functions[function_index];
            let operation = function.blocks[entry.0]
                .statements
                .iter_mut()
                .find_map(|statement| match statement {
                    Statement::CoreCollection { operation, .. } => Some(operation),
                    _ => None,
                })
                .expect("the injected core collection read should remain present");
            *operation = mir::CoreCollectionOperation::KeyAt { position, target };
            assert_malformed(&writable_key, "collection key is exposed writable");
            writable_key.functions[function_index].locals[target.0].writable = false;
            doriac::mir_validation::validate_program(&writable_key)
                .expect("dictionary keys remain readable as non-owning readonly views");
        } else {
            let mut writable_member = valid.clone();
            writable_member.functions[function_index].locals[target.0].writable = true;
            assert_malformed(
                &writable_member,
                "core collection writable value view lacks a writable source or eligible collection family",
            );
        }
    }
}

#[test]
fn constructor_child_views_require_the_exact_root_and_initialized_writable_field() {
    for nullable in [false, true] {
        let child_type = if nullable { "?Child" } else { "Child" };
        let source = format!(
            r#"
class Child {{}}
class Holder
{{
    writable {child_type} $child;
    function __construct() {{ $this->child = new Child(); }}
    function inspect(): int {{ return 1; }}
    function __destruct() {{}}
    function callback(): function(): int {{ return fn() with ($this) => $this->inspect(); }}
}}
function main(): void {{ let $holder = new Holder(); $holder->inspect(); }}
"#
        );
        let base = doriac::lower_source_to_mir("constructor-child-view-validation.doria", source)
            .expect("the baseline initializes its child without taking a writable receiver borrow");
        let holder = base
            .classes
            .iter()
            .find(|class| class.name == "Holder")
            .unwrap();
        let holder_id = holder.id;
        let property = holder
            .properties
            .iter()
            .find(|property| property.name == "child")
            .unwrap()
            .clone();
        let constructor_id = holder.constructor.unwrap();
        let constructor = &base.functions[constructor_id.0];
        let receiver = constructor.params[0];
        assert!(
            !constructor.locals[receiver.0].writable,
            "constructor this remains readonly"
        );
        let entry = constructor.entry_block;
        let initialized_at = constructor.blocks[entry.0].statements.iter().position(|statement| {
            matches!(statement, Statement::AssignProperty { property: target, kind: mir::PropertyWriteKind::Initialize, .. } if *target == property.id)
        }).expect("the child must be directly initialized in the constructor entry");

        let property_value = |object| match property.ty {
            Type::Class(class) => Rvalue::Class(ClassExpression::Property {
                class,
                object,
                property: property.id,
            }),
            Type::NullableClass(class) => {
                Rvalue::NullableClass(NullableClassExpression::Property {
                    class,
                    object,
                    property: property.id,
                })
            }
            _ => panic!("the child must retain its declared class or nullable-class type"),
        };
        let append_view = |function: &mut Function| {
            let id = LocalId(function.locals.len());
            function.locals.push(Local {
                id,
                name: "constructor_child_view".into(),
                ty: property.ty,
                writable: true,
                owned: false,
                synthetic: true,
                binding: None,
            });
            id
        };
        let expected_writable_error = if nullable {
            "requires a writable nullable class value"
        } else {
            "requires a writable class value"
        };

        let mut valid = base.clone();
        let function = &mut valid.functions[constructor_id.0];
        let view = append_view(function);
        function.blocks[entry.0].statements.insert(
            initialized_at + 1,
            Statement::AssignLocal {
                target: view,
                value: property_value(receiver),
            },
        );
        doriac::mir_validation::validate_program(&valid)
            .expect("initialized writable child views may derive from the exact constructor root");

        let mut readonly_field = valid.clone();
        readonly_field.classes[holder_id.0].properties[property.id.index].writable = false;
        assert_malformed(&readonly_field, expected_writable_error);

        let mut indirect_root = base.clone();
        let function = &mut indirect_root.functions[constructor_id.0];
        let alias_root = LocalId(function.locals.len());
        function.locals.push(Local {
            id: alias_root,
            name: "readonly_root_alias".into(),
            ty: Type::Class(holder_id),
            writable: false,
            owned: false,
            synthetic: true,
            binding: None,
        });
        let view = append_view(function);
        function.blocks[entry.0].statements.splice(
            initialized_at + 1..initialized_at + 1,
            [
                Statement::AssignLocal {
                    target: alias_root,
                    value: Rvalue::Class(ClassExpression::Local {
                        class: holder_id,
                        local: receiver,
                        transfer: false,
                    }),
                },
                Statement::AssignLocal {
                    target: view,
                    value: property_value(alias_root),
                },
            ],
        );
        assert_malformed(&indirect_root, expected_writable_error);

        let mut before_initialization = base.clone();
        let function = &mut before_initialization.functions[constructor_id.0];
        let view = append_view(function);
        function.blocks[entry.0].statements.insert(
            initialized_at,
            Statement::AssignLocal {
                target: view,
                value: property_value(receiver),
            },
        );
        assert_malformed(&before_initialization, "reads or exposes property");

        // A destructor's receiver is writable (decision log entry 42), so
        // only the readonly method is a readonly-receiver fixture here.
        let destructor = base
            .functions
            .iter()
            .find(|function| function.name == "Holder::__destruct")
            .expect("the destructor should be lowered");
        assert!(destructor.locals[destructor.params[0].0].writable);
        let mut outside_constructor = base.clone();
        let function = outside_constructor
            .functions
            .iter_mut()
            .find(|function| function.name == "Holder::inspect")
            .expect("the readonly nonconstructor method should be lowered");
        let object = function.params[0];
        assert!(
            !function.locals[object.0].writable,
            "fixture receiver must be readonly"
        );
        let view = append_view(function);
        function.blocks[function.entry_block.0]
            .statements
            .push(Statement::AssignLocal {
                target: view,
                value: property_value(object),
            });
        assert_malformed(&outside_constructor, expected_writable_error);

        let mut closure = base.clone();
        let function = closure
            .functions
            .iter_mut()
            .find(|function| function.closure.is_some())
            .expect("the readonly receiver capture should lower into its own function");
        let object = function
            .locals
            .iter()
            .find(|local| local.ty == Type::Class(holder_id))
            .expect("the closure must bind its captured receiver")
            .id;
        assert!(!function.locals[object.0].writable);
        let view = append_view(function);
        function.blocks[function.entry_block.0]
            .statements
            .push(Statement::AssignLocal {
                target: view,
                value: property_value(object),
            });
        assert_malformed(&closure, expected_writable_error);
    }
}

#[test]
fn closure_capture_binding_ownership_matches_invocation_not_environment_storage() {
    for (body, invocation_mode, owned) in [
        (
            "$child->value",
            mir::FunctionInvocationMode::Readonly,
            false,
        ),
        ("$child", mir::FunctionInvocationMode::Once, true),
    ] {
        let source = format!(
            r#"
class Child {{ int $value = 42; }}
function main(): void {{
    let $child = new Child();
    let $callback = fn() with (take $child) => {body};
}}
"#
        );
        let mut program = doriac::lower_source_to_mir("capture-binding.doria", &source).unwrap();
        doriac::mir_validation::validate_program(&program).unwrap();
        let descriptor = &program.closure_descriptors[0];
        assert_eq!(descriptor.invocation_mode, invocation_mode);
        let layout = &program.closure_environment_layouts[descriptor
            .environment_layout
            .expect("owned capture has an environment")
            .0];
        assert_eq!(
            layout.fields[0].storage,
            mir::ClosureEnvironmentStorage::Owned
        );
        let function_id = descriptor.entry_function;
        let function = program
            .functions
            .iter_mut()
            .find(|function| function.id == function_id)
            .unwrap();
        let capture = function.closure.as_ref().unwrap().capture_locals[0].1;
        assert_eq!(function.locals[capture.0].owned, owned);
        function.locals[capture.0].owned = !owned;
        assert_malformed(
            &program,
            "closure environment field binding has incompatible type or access",
        );
    }
}

#[test]
fn unused_move_returns_cannot_erase_or_forge_their_borrow_contract() {
    for (input, output, value) in [
        ("Book", "Book", "$source"),
        ("?Book", "?Book", "$source"),
        ("List<Book>", "Book", "$source[0]"),
        ("List<Book>", "?Book", "$source[0]"),
        ("List<?Book>", "?Book", "$source[0]"),
        ("List<int>", "List<int>", "$source"),
        ("?List<int>", "?List<int>", "$source"),
        ("List<List<int>>", "List<int>", "$source[0]"),
        ("List<List<int>>", "?List<int>", "$source[0]"),
        ("List<List<int>>", "?List<int>", "$source->first"),
        ("List<?List<int>>", "?List<int>", "$source->last"),
        ("Deque<List<int>>", "?List<int>", "$source->peekFront"),
        ("Deque<?List<int>>", "?List<int>", "$source->peekBack"),
        (
            "Dictionary<string, List<int>>",
            "?List<int>",
            "$source->get(\"slot\")",
        ),
        ("Bytes", "Bytes", "$source"),
        ("mixed", "mixed", "$source"),
        ("?mixed", "?mixed", "$source"),
        ("List<mixed>", "?mixed", "$source->first"),
        ("List<?mixed>", "?mixed", "$source->last"),
        ("Deque<mixed>", "?mixed", "$source->peekFront"),
        ("Deque<?mixed>", "?mixed", "$source->peekBack"),
        (
            "Dictionary<string, mixed>",
            "?mixed",
            "$source->get(\"slot\")",
        ),
    ] {
        let source = format!(
            "class Book {{}}\n\
             function first({input} $source, int $other): {output} {{ return {value}; }}"
        );
        let program = doriac::lower_library_source_to_mir("unused-return-borrow.doria", &source)
            .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
        doriac::mir_validation::validate_program(&program).unwrap();
        let first = program
            .functions
            .iter()
            .find(|function| function.name == "first")
            .unwrap();
        let borrow = first.return_borrow.unwrap();
        assert_eq!(borrow.kind, mir::ReturnBorrowKind::Value, "{source}");
        for forged in [
            None,
            Some(mir::ReturnBorrow {
                source: mir::BorrowSource::Parameter(1),
                ..borrow
            }),
            Some(mir::ReturnBorrow {
                kind: mir::ReturnBorrowKind::Retained,
                ..borrow
            }),
        ] {
            let mut invalid = program.clone();
            invalid.functions[first.id.0].return_borrow = forged;
            assert_malformed(
                &invalid,
                "move-value return loses its declared borrow provenance",
            );
        }
    }
}

#[test]
fn collection_removal_returns_owned_values_without_borrowing_the_container() {
    for element in [
        "Book",
        "Readable",
        "function(): int",
        "List<int>",
        "?List<int>",
        "mixed",
        "?mixed",
        "Parcel",
    ] {
        let nullable = format!("?{}", element.trim_start_matches('?'));
        for (collection, output, operation) in [
            (format!("List<{element}>"), nullable.clone(), "pop()"),
            (
                format!("List<{element}>"),
                element.to_owned(),
                "removeAt(0)",
            ),
            (
                format!("Dictionary<string, {element}>"),
                nullable.clone(),
                "remove(\"slot\")",
            ),
            (
                format!("SortedDictionary<string, {element}>"),
                nullable.clone(),
                "remove(\"slot\")",
            ),
            (format!("Deque<{element}>"), nullable.clone(), "popFront()"),
            (format!("Deque<{element}>"), nullable.clone(), "popBack()"),
        ] {
            let source = format!(
                "interface Readable {{ function read(): int; }}\n\
                 class Book implements Readable {{ function read(): int {{ return 7; }} }}\n\
                 enum Parcel {{ case Item(Book $book); }}\n\
                 function remove(writable {collection} $source): {output} {{\n\
                     return $source->{operation};\n\
                 }}"
            );
            let program =
                doriac::lower_library_source_to_mir("owned-removal-return.doria", &source)
                    .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
            doriac::mir_validation::validate_program(&program)
                .unwrap_or_else(|error| panic!("{source}\n{error:#?}"));
            let remove = program
                .functions
                .iter()
                .find(|function| function.name == "remove")
                .unwrap();
            assert_eq!(remove.return_borrow, None, "{source}");
            let mut invalid = program.clone();
            invalid.functions[remove.id.0].return_borrow = Some(mir::ReturnBorrow {
                source: mir::BorrowSource::Parameter(0),
                writable: false,
                kind: mir::ReturnBorrowKind::Value,
                lifetime: mir::RetainedLifetime::LastUse,
            });
            assert_malformed(
                &invalid,
                "move-value return loses its declared borrow provenance",
            );
        }
    }
}

#[test]
fn nullable_callable_absence_is_neutral_but_conflicting_provenance_is_rejected() {
    let mut program = doriac::lower_library_source_to_mir(
        "nullable-callable-provenance.doria",
        r#"
class Source {
    int $value = 42;
    function make(): function(): int { return fn() with ($this) => $this->value; }
}
function forward(?Source $source): ?function(): int { return $source?->make(); }
function independent(): function(): int { return fn() => 0; }
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();

    let mut missing_provenance = program.clone();
    missing_provenance
        .functions
        .iter_mut()
        .find(|function| function.name == "forward")
        .unwrap()
        .return_borrow = None;
    assert_malformed(
        &missing_provenance,
        "move-value return loses its declared borrow provenance",
    );

    let independent = program
        .functions
        .iter()
        .find(|function| function.name == "independent")
        .unwrap()
        .id;
    let forward = program
        .functions
        .iter_mut()
        .find(|function| function.name == "forward")
        .unwrap();
    let null_value = forward
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::AssignLocal {
                value:
                    Rvalue::NullableFunction(value @ mir::NullableFunctionExpression::Null { .. }),
                ..
            } => Some(value),
            _ => None,
        })
        .expect("null-safe call must assign an absent result on its null branch");
    let mir::NullableFunctionExpression::Null { function_type } = *null_value else {
        unreachable!();
    };
    *null_value = mir::NullableFunctionExpression::Present(mir::FunctionExpression::Call {
        span: forward.source_span,
        function_type,
        function: independent,
        args: Vec::new(),
        return_borrow: None,
    });
    // Independent owned callbacks can satisfy the conservative retained-source
    // contract. They must not be relabeled as borrowed callback carriers.
    doriac::mir_validation::validate_program(&program).unwrap();
    program
        .functions
        .iter_mut()
        .find(|function| function.name == "forward")
        .unwrap()
        .return_borrow
        .as_mut()
        .unwrap()
        .kind = mir::ReturnBorrowKind::Value;
    assert_malformed(
        &program,
        "move-value return loses its declared borrow provenance",
    );
}

#[test]
fn callable_arguments_preserve_returned_capture_provenance() {
    for (callback_type, body) in [
        ("function(): int", "$callback() == 42"),
        ("?function(): int", "$callback == null"),
    ] {
        let source = format!(
            r#"
function capture({callback_type} $callback): function(): bool {{
    return fn() with ($callback) => {body};
}}
function forward({callback_type} $callback): function(): bool {{
    return capture($callback);
}}
"#
        );
        let program =
            doriac::lower_library_source_to_mir("callable-provenance.doria", &source).unwrap();
        doriac::mir_validation::validate_program(&program).unwrap();
        let mut missing_provenance = program.clone();
        let forward = missing_provenance
            .functions
            .iter_mut()
            .find(|function| function.name == "forward")
            .unwrap();
        assert_eq!(
            forward.return_borrow,
            Some(mir::ReturnBorrow {
                kind: mir::ReturnBorrowKind::Retained,
                source: mir::BorrowSource::Parameter(0),
                writable: false,
                lifetime: doriac::types::RetainedLifetime::LastUse,
            })
        );
        forward.return_borrow = None;
        assert_malformed(
            &missing_provenance,
            "move-value return loses its declared borrow provenance",
        );
    }
}

#[test]
fn callable_carrier_ownership_is_validated_separately_from_retained_sources() {
    let program = doriac::lower_source_to_mir(
        "callable-carrier-ownership.doria",
        r#"
class Source {
    int $value = 42;
    function __construct(take function(): int $stored) {}
    function lend(): function(): int { return $this->stored; }
    function fresh(): function(): int { return fn() with ($this) => $this->value; }
    function optional(): ?function(): int { return $this->stored; }
}
function main(): void {
    let $source = new Source(fn() => 41);
    let $borrowed = $source->lend();
    let $owned = $source->fresh();
    let $optional = $source->optional();
    echo "{$borrowed()} {$owned()}";
    if ($optional != null) { echo $optional(); }
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();

    for (name, kind) in [
        ("Source::lend", mir::ReturnBorrowKind::Value),
        ("Source::fresh", mir::ReturnBorrowKind::Retained),
        ("Source::optional", mir::ReturnBorrowKind::Value),
    ] {
        let function = program
            .functions
            .iter()
            .find(|function| function.name == name)
            .unwrap();
        assert_eq!(function.return_borrow.unwrap().kind, kind, "{name}");
        let mut forged = program.clone();
        let function = &mut forged.functions[function.id.0];
        let borrow = function.return_borrow.as_mut().unwrap();
        match kind {
            // The stored function's own sources last until cleanup, so a
            // retained result would have to last that long too.
            mir::ReturnBorrowKind::Value => {
                borrow.kind = mir::ReturnBorrowKind::Retained;
                borrow.lifetime = mir::RetainedLifetime::Cleanup;
            }
            mir::ReturnBorrowKind::Retained => borrow.kind = mir::ReturnBorrowKind::Value,
        }
        assert_malformed(
            &forged,
            "move-value return loses its declared borrow provenance",
        );
    }

    for (name, owns) in [("borrowed", false), ("owned", true), ("optional", false)] {
        let mut forged = program.clone();
        let main = forged
            .functions
            .iter_mut()
            .find(|function| function.name == "main")
            .unwrap();
        let local = main
            .locals
            .iter_mut()
            .find(|local| local.name == name)
            .unwrap();
        assert_eq!(local.owned, owns, "{name}");
        local.owned = !owns;
        assert!(
            doriac::mir_validation::validate_program(&forged).is_err(),
            "{name}"
        );
    }
}

#[test]
fn indirect_value_returns_allow_temporary_owner_cleanup_without_retained_loans() {
    for nullable in [false, true] {
        for checked in [false, true] {
            let ty = if nullable { "?Guard" } else { "Guard" };
            let (parameters, body, invocation) = if checked {
                (
                    format!("{ty} $guard, bool $fail"),
                    "if ($fail) { throw new Failure(\"failed\"); } return $guard;",
                    "try { inspect($identity(new Guard(), false)); } catch (Failure) {}",
                )
            } else {
                (
                    format!("{ty} $guard"),
                    "return $guard;",
                    "inspect($identity(new Guard()));",
                )
            };
            let source = format!(
                r#"
class Guard {{}}
class Failure implements Error {{ function __construct(string $message) {{}} }}
function inspect({ty} $guard): void {{}}
function main(): void {{
    let $identity = function ({parameters}): {ty} {{ {body} }};
    {invocation}
}}
"#
            );
            let program =
                doriac::lower_source_to_mir("indirect-value-owner-cleanup.doria", &source).unwrap();
            doriac::mir_validation::validate_program(&program).unwrap();
            let main = program
                .functions
                .iter()
                .find(|function| function.name == "main")
                .unwrap();
            let (function_type, result) = main
                .blocks
                .iter()
                .find_map(|block| match block.terminator {
                    Terminator::IndirectCall {
                        function_type,
                        result: Some(result),
                        ..
                    }
                    | Terminator::CheckedIndirectCall {
                        function_type,
                        result: Some(result),
                        ..
                    } => Some((function_type, result)),
                    _ => None,
                })
                .expect("identity invocation must use the indirect result path");
            assert_eq!(
                program.function_types[function_type.0]
                    .return_borrow
                    .unwrap()
                    .kind,
                mir::ReturnBorrowKind::Value
            );
            assert!(!main.locals[result.0].owned);
            let guard = program
                .classes
                .iter()
                .find(|class| class.name == "Guard")
                .unwrap()
                .id;
            assert!(main.blocks.iter().flat_map(|block| &block.statements).any(
                |statement| matches!(statement, Statement::DropClass { class, .. } if *class == guard)
            ));
        }
    }
}

#[test]
fn collection_mutations_cannot_erase_normal_or_exceptional_store_contracts() {
    let program = doriac::lower_source_to_mir(
        "stored-callback-contracts.doria",
        r#"
class Source { int $value = 7; }
function capture(Source $source): function(): int { return fn() with ($source) => $source->value; }
function install(writable List<function(): int> $items, Source $source): void {
    $items->add(capture($source));
    echo "stored;";
}
interface InstallerContract {
    function install(writable List<function(): int> $items, Source $source): void;
}
class Installer implements InstallerContract {
    function install(writable List<function(): int> $items, Source $source): void {
        install($items, $source);
    }
}
function main(): void {
    let $source = new Source();
    writable List<function(): int> $items = [];
    InstallerContract $installer = new Installer();
    $installer->install($items, $source);
    let $callback = function (writable List<function(): int> $items, Source $source): void {
        install($items, $source);
    };
    $callback($items, $source);
    echo $items[0]();
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let entry = program
        .interface_vtables
        .iter()
        .find(|table| program.interface_types[table.interface.0].name == "InstallerContract")
        .unwrap()
        .methods[0];
    for function in [
        program
            .functions
            .iter()
            .find(|f| f.name == "install")
            .unwrap()
            .id,
        program
            .functions
            .iter()
            .find(|f| f.name == "Installer::install")
            .unwrap()
            .id,
        entry,
        program
            .functions
            .iter()
            .find(|f| f.closure.is_some() && f.params.len() == 3)
            .unwrap()
            .id,
    ] {
        for exceptional in [false, true] {
            let mut erased = program.clone();
            let plan = erased.functions[function.0]
                .blocks
                .iter_mut()
                .flat_map(|block| &mut block.statements)
                .find_map(|statement| match statement {
                    Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => {
                        Some(plan)
                    }
                    _ => None,
                })
                .unwrap();
            let stores = if exceptional {
                &mut plan.exceptional_stores
            } else {
                &mut plan.stores
            };
            assert!(!stores.is_empty());
            stores.clear();
            assert_malformed(&erased, "stored owner loses or outlives");
        }
    }
}

#[test]
fn core_collection_mutations_cannot_erase_their_storage_origins() {
    let program = doriac::lower_source_to_mir(
        "core-stored-origin.doria",
        r#"
class Key implements Equatable<Key>, Hashable {
    function __construct(int $value) {}
    function equals(Key $other): bool { return $this->value == $other->value; }
    function hash(): uint64 { return 1; }
}
class Source { int $value = 7; }
function capture(Source $source): function(): int { return fn() with ($source) => $source->value; }
function install(writable Dictionary<Key, function(): int> $items, Source $source): void {
    $items[new Key(1)] = capture($source);
}
function main(): void {
    let $source = new Source();
    writable Dictionary<Key, function(): int> $items = [];
    install($items, $source);
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    for exchange in [false, true] {
        let mut erased = program.clone();
        let install = erased
            .functions
            .iter_mut()
            .find(|f| f.name == "install")
            .unwrap();
        let origin = install
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.statements)
            .find_map(|statement| match statement {
                Statement::CoreCollection {
                    operation: mir::CoreCollectionOperation::Insert { storage_origin, .. },
                    ..
                } if !exchange => Some(storage_origin),
                Statement::CoreCollection {
                    operation: mir::CoreCollectionOperation::Exchange { storage_origin, .. },
                    ..
                } if exchange => Some(storage_origin),
                _ => None,
            })
            .unwrap();
        assert!(origin.take().is_some());
        assert_malformed(&erased, "collection mutation loses its stored owner origin");
    }
}

#[test]
fn collection_literals_cannot_erase_element_loans_or_drop_their_sources_early() {
    for (ty, literal) in [
        ("List<Iterator<int>>", "[new Cursor($source)]"),
        ("Iterator<int>[]", "[new Cursor($source)]"),
        ("List<List<Iterator<int>>>", "[[new Cursor($source)]]"),
    ] {
        let source = format!(
            r#"
class Cursor implements Iterator<int> {{
    function __construct(borrow List<int> $source) {{}}
    function hasCurrent(): bool {{ return true; }}
    function getCurrent(): int {{ return $this->source[0]; }}
    writable function advance(): void {{}}
}}
function make(List<int> $source): {ty} {{ return {literal}; }}
function main(): void {{ let $source = [7]; {ty} $items = make($source); }}
"#
        );
        let program =
            doriac::lower_source_to_mir("stored-element-lifetimes.doria", &source).unwrap();
        doriac::mir_validation::validate_program(&program).unwrap();
        let mut erased = program.clone();
        let make = erased
            .functions
            .iter_mut()
            .find(|f| f.name == "make")
            .unwrap();
        for statement in make
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.statements)
        {
            if let Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) =
                statement
            {
                plan.returns.clear();
                plan.returned_storage = None;
            }
        }
        assert_malformed(&erased, "retained source");

        let mut early_drop = program.clone();
        let main = early_drop
            .functions
            .iter_mut()
            .find(|f| f.name == "main")
            .unwrap();
        let source = main
            .locals
            .iter()
            .find(|local| local.name == "source")
            .unwrap()
            .id;
        let items = main
            .locals
            .iter()
            .find(|local| local.name == "items")
            .unwrap()
            .id;
        let drop = main.blocks.iter().flat_map(|block| &block.statements)
            .find(|statement| matches!(statement, Statement::DropCollection { local, .. } if *local == source))
            .unwrap().clone();
        for block in &mut main.blocks {
            block.statements.retain(|statement| !matches!(statement, Statement::DropCollection { local, .. } if *local == source));
        }
        let block = main.blocks.iter_mut().find(|block| block.statements.iter().any(|statement| matches!(statement, Statement::DropCollection { local, .. } if *local == items))).unwrap();
        let index = block.statements.iter().position(|statement| matches!(statement, Statement::DropCollection { local, .. } if *local == items)).unwrap();
        block.statements.insert(index, drop);
        assert_malformed(&early_drop, "retains it");
    }
}

#[test]
fn indirect_retained_closure_keeps_its_source_through_last_use() {
    let program = doriac::lower_source_to_mir(
        "indirect-retained-carrier-cleanup.doria",
        r#"
class Source { writable int $value = 7; }
function main(): void {
    writable Source $source = new Source();
    let $factory = function (Source $source): function(): int {
        return fn() with ($source) => $source->value;
    };
    {
        let $owned = $factory($source);
        let $observed = $owned();
        $source->value = 8;
    }
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let main = program
        .functions
        .iter()
        .find(|function| function.name == "main")
        .unwrap();
    let source = main
        .locals
        .iter()
        .find(|local| local.name == "source")
        .unwrap();
    let Type::Class(class) = source.ty else {
        panic!("retained source must be a class owner");
    };
    let owned = main
        .locals
        .iter()
        .find(|local| local.name == "owned")
        .unwrap();
    assert!(owned.owned);
    let mutation = main
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find(|statement| {
            matches!(statement, Statement::AssignProperty { object, .. } if *object == source.id)
        })
        .expect("source mutation must be allowed after the callback's last use")
        .clone();
    let (block, invocation) = main
        .blocks
        .iter()
        .find_map(|block| {
            block
                .statements
                .iter()
                .position(|statement| {
                    matches!(statement, Statement::AssignLocal {
                        value: Rvalue::Function(mir::FunctionExpression::Local { local, transfer: false, .. }),
                        ..
                    } if *local == owned.id)
                })
                .map(|index| (block.id, index))
        })
        .expect("the callback must be borrowed for its invocation");
    for invalid_access in [
        Statement::DropClass {
            local: source.id,
            class,
            runs_destructor: true,
        },
        mutation,
    ] {
        let mut invalid = program.clone();
        let function = &mut invalid.functions[main.id.0];
        let invocation = if matches!(invalid_access, Statement::DropClass { .. }) {
            // Isolate the retained carrier's lifetime guard: no later ordinary
            // source access or second source drop may mask the premature end.
            for block in &mut function.blocks {
                block.statements.retain(|statement| {
                    !matches!(statement, Statement::AssignProperty { object, .. } if *object == source.id)
                        && !matches!(statement, Statement::DropClass { local, .. } if *local == source.id)
                });
            }
            function.blocks[block.0]
                .statements
                .iter()
                .position(|statement| {
                    matches!(statement, Statement::AssignLocal {
                        value: Rvalue::Function(mir::FunctionExpression::Local { local, transfer: false, .. }),
                        ..
                    } if *local == owned.id)
                })
                .expect("the future callback invocation must remain in the early-source-drop fixture")
        } else {
            invocation
        };
        function.blocks[block.0]
            .statements
            .insert(invocation, invalid_access);
        assert_malformed(&invalid, "retains it");
    }
}

#[test]
fn indirect_value_returned_iterator_preserves_inherited_source_loans() {
    let mut program = doriac::lower_source_to_mir(
        "indirect-iterator-value-provenance.doria",
        r#"
class Cursor implements Iterator<int> {
    function __construct(borrow List<int> $source) {}
    function hasCurrent(): bool { return true; }
    function getCurrent(): int { return $this->source[0]; }
    writable function advance(): void {}
}
function relay(Cursor $cursor): Cursor {
    let $identity = function (Cursor $value): Cursor { return $value; };
    return $identity($cursor);
}
function main(): void {
    writable List<int> $source = [7];
    {
        let $cursor = new Cursor($source);
        let $borrowed = relay($cursor);
        let $observed = $borrowed->getCurrent();
    }
    $source->add(8);
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let relay = program
        .functions
        .iter_mut()
        .find(|function| function.name == "relay")
        .unwrap();
    assert_eq!(
        relay.return_borrow.unwrap().kind,
        mir::ReturnBorrowKind::Value
    );
    let source = relay.params[0];
    let plan = relay
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => Some(plan),
            _ => None,
        })
        .expect("borrowed iterator forwarding must preserve its inherited source contract");
    assert!(plan
        .returns
        .iter()
        .any(|loan| loan.local == source && loan.inherited));
    // Value-return aliasing must inherit existing loans, not erase them along
    // with the spurious new loan that ordinary returned aliases used to gain.
    plan.returns.clear();
    assert_malformed(&program, "retained source loan");
}

#[test]
fn indirect_value_returned_element_does_not_inherit_its_cursor_loans() {
    for (result, observation) in [
        ("Book", "let $observed = $borrowed->value;"),
        (
            "?Book",
            "if ($borrowed != null) { let $observed = $borrowed->value; }",
        ),
    ] {
        let source = format!(
            r#"
class Book {{ function __construct(int $value) {{}} }}
class Cursor implements Iterator<Book> {{
    function __construct(borrow List<Book> $source) {{}}
    function hasCurrent(): bool {{ return true; }}
    function getCurrent(): Book {{ return $this->source[0]; }}
    writable function advance(): void {{}}
}}
function relay(Cursor $cursor): {result} {{
    let $select = function (Cursor $value): {result} {{ return $value->getCurrent(); }};
    return $select($cursor);
}}
function main(): void {{
    writable List<Book> $source = [new Book(7)];
    {{
        let $cursor = new Cursor($source);
        let $borrowed = relay($cursor);
        {observation}
    }}
    $source->add(new Book(8));
}}
"#
        );
        let program = doriac::lower_source_to_mir("indirect-cursor-element.doria", &source)
            .unwrap_or_else(|errors| panic!("{source}\n{errors:#?}"));
        doriac::mir_validation::validate_program(&program).unwrap();
        let relay = program
            .functions
            .iter()
            .find(|function| function.name == "relay")
            .unwrap();
        assert_eq!(
            relay.return_borrow.unwrap().kind,
            mir::ReturnBorrowKind::Value
        );
        assert!(relay.blocks.iter().all(|block| {
            block.statements.iter().all(|statement| match statement {
                Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => {
                    plan.returns.is_empty()
                }
                _ => true,
            })
        }));
    }
}

#[test]
fn writable_calls_preserve_the_passed_view_but_invalidate_other_views() {
    let mut valid = doriac::lower_source_to_mir(
        "writable-view-lifetime.doria",
        r#"
class Box { writable int $value = 0; }
function change(writable Box $value): void { $value->value++; }
function overlap(writable Box $left, Box $right): void {}
function main(): void {
    let writable $owner = new Box();
    change($owner);
    let $reach = function(writable Box $left, Box $right): void { overlap($left, $right); };
}
"#,
    )
    .unwrap();
    let overlap = valid
        .functions
        .iter()
        .find(|function| function.name == "overlap")
        .unwrap()
        .id;
    let main = valid.entry.0;
    let function = &mut valid.functions[main];
    let owner = function
        .locals
        .iter()
        .find(|local| local.name == "owner")
        .unwrap()
        .id;
    let Type::Class(class) = function.locals[owner.0].ty else {
        panic!("fixture owner must be a class");
    };
    let view = LocalId(function.locals.len());
    let passed = LocalId(view.0 + 1);
    for local in [view, passed] {
        let mut slot = borrowed_class_local(local.0, class);
        slot.writable = true;
        function.locals.push(slot);
    }
    let borrow = |local| {
        Rvalue::Class(ClassExpression::Local {
            class,
            local,
            transfer: false,
        })
    };
    let block = function
        .blocks
        .iter_mut()
        .find(|block| {
            block
                .statements
                .iter()
                .any(|statement| matches!(statement, Statement::CallVoid { .. }))
        })
        .unwrap();
    let block_id = block.id;
    let call_index = block
        .statements
        .iter()
        .position(|statement| matches!(statement, Statement::CallVoid { .. }))
        .unwrap();
    let mut call = block.statements[call_index].clone();
    let Statement::CallVoid { args, .. } = &mut call else {
        unreachable!()
    };
    args[0] = borrow(passed);
    block.statements.splice(
        call_index..=call_index,
        [
            Statement::AssignLocal {
                target: view,
                value: borrow(owner),
            },
            Statement::AssignLocal {
                target: passed,
                value: borrow(view),
            },
            call.clone(),
            call,
        ],
    );
    doriac::mir_validation::validate_program(&valid)
        .expect("a writable call must leave its passed receiver view usable");
    doriac::mir_interpreter::interpret(&valid).unwrap();

    let mut stale = valid.clone();
    let Statement::CallVoid { args, .. } =
        &mut stale.functions[main].blocks[block_id.0].statements[call_index + 2]
    else {
        unreachable!()
    };
    args[0] = borrow(view);
    assert_malformed(&stale, "source access conflicts with a live borrowed view");

    let mut ended = valid.clone();
    ended.functions[main].blocks[block_id.0].statements.insert(
        call_index + 3,
        Statement::DropClass {
            class,
            local: owner,
            runs_destructor: true,
        },
    );
    assert_malformed(&ended, "source access conflicts with a live borrowed view");

    let mut conflicting = valid;
    conflicting.functions[main].blocks[block_id.0].statements[call_index + 2] =
        Statement::CallVoid {
            span: Default::default(),
            function: overlap,
            args: vec![borrow(view), borrow(passed)],
        };
    assert_malformed(
        &conflicting,
        "source access conflicts with a live borrowed view",
    );
}

#[test]
fn redefining_a_borrow_carrier_preserves_other_readonly_views() {
    let mut program = doriac::lower_source_to_mir(
        "borrow-carrier-redefinition.doria",
        r#"
class Box { writable int $value = 0; }
function inspect(Box $left, Box $right): void { echo $left->value; echo $right->value; }
function main(): void { let writable $owner = new Box(); inspect($owner, $owner); }
"#,
    )
    .unwrap();
    let inspect = program
        .functions
        .iter()
        .find(|function| function.name == "inspect")
        .unwrap()
        .id;
    let main = program.entry.0;
    let function = &mut program.functions[main];
    let owner = function
        .locals
        .iter()
        .find(|local| local.name == "owner")
        .unwrap()
        .id;
    let Type::Class(class) = function.locals[owner.0].ty else {
        unreachable!()
    };
    let left = LocalId(function.locals.len());
    let right = LocalId(left.0 + 1);
    function.locals.extend([
        borrowed_class_local(left.0, class),
        borrowed_class_local(right.0, class),
    ]);
    // Reusable compiler temporaries are not readonly source bindings.
    function.locals[left.0].synthetic = true;
    function.locals[right.0].synthetic = true;
    let borrow = |local| {
        Rvalue::Class(ClassExpression::Local {
            class,
            local,
            transfer: false,
        })
    };
    let block = function
        .blocks
        .iter_mut()
        .find(|block| {
            matches!(&block.terminator, Terminator::CheckedCall { function, .. } if *function == inspect)
        })
        .unwrap();
    let Terminator::CheckedCall { args, .. } = &mut block.terminator else {
        unreachable!()
    };
    *args = vec![borrow(left), borrow(right)];
    block.statements.extend([
        Statement::AssignLocal {
            target: left,
            value: borrow(owner),
        },
        Statement::AssignLocal {
            target: right,
            value: borrow(owner),
        },
        Statement::AssignLocal {
            target: left,
            value: borrow(owner),
        },
    ]);
    doriac::mir_validation::validate_program(&program)
        .expect("redefining a borrowed carrier does not mutate its shared source");
    let output = doriac::mir_interpreter::interpret(&program).unwrap();
    assert_eq!(output.stdout, b"00");
    assert_eq!(output.stderr, b"");
    assert_eq!(output.exit_status, 0);

    let mut conflicting = program;
    conflicting.functions[main].locals[right.0].writable = true;
    assert_malformed(
        &conflicting,
        "source access conflicts with a live borrowed view",
    );
}

#[test]
fn mixed_null_is_neutral_but_borrowed_values_cannot_become_owners() {
    let source = r#"
function inspect(mixed $value): void {
    mixed $owned = 42;
}
function empty(): mixed { return null; }
function consume(take mixed $value): void {}
function main(): void {
    writable mixed $value = null;
    $value = 42;
    $value = null;
    $value = empty();
    inspect(null);
    consume(null);
}
"#;
    let valid = doriac::lower_source_to_mir("mixed-null-ownership.doria", source).unwrap();
    doriac::mir_validation::validate_program(&valid).unwrap();
    doriac::mir_interpreter::interpret(&valid).unwrap();
    for (owned, expected) in [
        (true, "receives a borrowed value"),
        (false, "receives an owning value"),
    ] {
        let mut malformed = valid.clone();
        let function = malformed
            .functions
            .iter_mut()
            .find(|function| function.name == "inspect")
            .unwrap();
        let local = function
            .locals
            .iter_mut()
            .find(|local| local.name == "owned")
            .unwrap();
        local.owned = owned;
        if owned {
            let target_local = local.id;
            let value = function
                .blocks
                .iter_mut()
                .flat_map(|block| &mut block.statements)
                .find_map(|statement| match statement {
                    Statement::AssignLocal { target, value } if *target == target_local => {
                        Some(value)
                    }
                    _ => None,
                })
                .unwrap();
            *value = Rvalue::Mixed(MixedExpression::Local {
                local: function.params[0],
                transfer: false,
            });
        }
        assert_malformed(&malformed, expected);
    }
}

#[test]
fn shared_validator_requires_a_dominating_hierarchy_proof_for_narrowed_class_locals() {
    let source = r#"
open class Shape {}
class Circle extends Shape { function radius(): int { return 42; } }

function main(): void
{
    Shape $shape = new Circle();
    if ($shape is Circle) {
        Circle $circle = $shape;
        echo "{$circle->radius()}\n";
    }
}
"#;
    let mut program = doriac::lower_source_to_mir("hierarchy-proof.doria", source)
        .expect("valid hierarchy narrowing should lower");
    doriac::mir_validation::validate_program(&program)
        .expect("the lowered hierarchy proof should dominate its narrowed use");

    let condition = program
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .find_map(|block| match &mut block.terminator {
            Terminator::Branch {
                condition: condition @ BoolExpression::ClassIs { .. },
                ..
            } => Some(condition),
            _ => None,
        })
        .expect("fixture should contain a hierarchy type test");
    *condition = BoolExpression::Use {
        operand: Operand::Scalar(ScalarValue::Bool(true)),
    };

    assert_malformed(&program, "without a dominating hierarchy `is` proof");
}

fn checked_call_mut(program: &mut Program) -> &mut Terminator {
    program
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .map(|block| &mut block.terminator)
        .find(|terminator| matches!(terminator, Terminator::CheckedCall { .. }))
        .expect("fixture should contain a checked call")
}

fn checked_construct_mut(program: &mut Program) -> &mut Terminator {
    program
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .map(|block| &mut block.terminator)
        .find(|terminator| matches!(terminator, Terminator::CheckedConstruct { .. }))
        .expect("fixture should contain checked construction")
}

#[test]
fn shared_validator_rejects_malformed_checked_error_metadata_and_origins() {
    let source = include_str!("../../../examples/native/main_checked_error_catch.doria");
    let valid = doriac::lower_source_to_mir("checked-error-metadata.doria", source)
        .expect("valid checked-error source should lower");
    doriac::mir_validation::validate_program(&valid)
        .expect("valid checked-error MIR should validate");

    let mut wrong_descriptor_id = valid.clone();
    wrong_descriptor_id.error_descriptors[0].id = mir::ErrorDescriptorId(7);
    assert_malformed(&wrong_descriptor_id, "descriptor table slot 0");

    let mut unbound_descriptor = valid.clone();
    unbound_descriptor.classes[0].error_descriptor = None;
    assert_malformed(&unbound_descriptor, "is not bound to class#0");

    let mut missing_origin_slot = valid.clone();
    missing_origin_slot.classes[0].error_origin_offset = None;
    assert_malformed(&missing_origin_slot, "has no hidden origin slot");

    let mut wrong_message = valid.clone();
    wrong_message.error_descriptors[0].message_property = PropertyId {
        class: ClassId(0),
        index: 99,
    };
    assert_malformed(&wrong_message, "property99");

    let mut wrong_type_name = valid.clone();
    wrong_type_name.error_descriptors[0].type_name = "OtherFailure".to_string();
    assert_malformed(&wrong_type_name, "type name does not match");

    let mut wrong_origin_id = valid.clone();
    wrong_origin_id.error_origins[0].id = mir::ErrorOriginId(4);
    assert_malformed(&wrong_origin_id, "origin table slot 0");

    let mut unknown_origin = valid.clone();
    let ensure = unknown_origin
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .flat_map(|block| &mut block.statements)
        .find(|statement| matches!(statement, Statement::EnsureErrorOrigin { .. }))
        .expect("direct throw should set an origin");
    let Statement::EnsureErrorOrigin { origin, .. } = ensure else {
        unreachable!()
    };
    *origin = mir::ErrorOriginId(99);
    assert_malformed(&unknown_origin, "Error origin#99 does not exist");
}

#[test]
fn shared_validator_rejects_missing_or_forged_io_progress_projections() {
    let source = r#"
class OtherFailure implements Error
{
    function __construct(string $message) {}
}
function main(): void
{
    let $error = new Doria\Std\Io\IoError(
        "failed", Doria\Std\Io\IoOperation::Write,
        Doria\Std\Io\IoTarget::StandardOutput, Doria\Std\Io\IoErrorReason::Other
    );
    let $other = new OtherFailure("other");
}
"#;
    let valid = doriac::lower_source_to_mir("io-progress-projections.doria", source)
        .expect("compatible IoError construction should lower");
    doriac::mir_validation::validate_program(&valid).unwrap();
    let index = valid
        .error_descriptors
        .iter()
        .position(|descriptor| descriptor.type_name == doriac::compiler_known_io::IO_ERROR)
        .unwrap();
    let projection = valid.error_descriptors[index]
        .io_transferred_byte_count_property
        .expect("IoError owns the progress projection");

    let mut missing = valid.clone();
    missing.error_descriptors[index].io_transferred_byte_count_property = None;
    assert_malformed(&missing, "progress metadata inconsistent");

    let mut wrong_property = valid.clone();
    wrong_property.error_descriptors[index].io_transferred_byte_count_property =
        Some(valid.error_descriptors[index].message_property);
    assert_malformed(&wrong_property, "invalid transferred-byte-count projection");

    let mut writable = valid.clone();
    writable.classes[projection.class.0].properties[projection.index].writable = true;
    assert_malformed(&writable, "invalid transferred-byte-count projection");

    let mut forged = valid.clone();
    let other = forged
        .error_descriptors
        .iter_mut()
        .find(|descriptor| descriptor.type_name == "OtherFailure")
        .unwrap();
    other.io_transferred_byte_count_property = Some(other.message_property);
    assert_malformed(&forged, "progress metadata inconsistent");
}

#[test]
fn shared_validator_rejects_malformed_ambient_profiles_and_finalizer_replacement() {
    let ambient = doriac::lower_source_to_mir(
        "ambient-profile.doria",
        r#"
function helper(): void { echo "ambient"; }
function main(): void { helper(); }
"#,
    )
    .expect("valid ambient source should lower");

    let mut duplicate_ambient = ambient.clone();
    let helper = duplicate_ambient
        .functions
        .iter_mut()
        .find(|function| function.name == "helper")
        .expect("helper should exist");
    helper
        .ambient_checked_effects
        .push(helper.ambient_checked_effects[0]);
    assert_malformed(
        &duplicate_ambient,
        "checked effect set contains a duplicate",
    );

    let mut incomplete_profile = ambient;
    let helper = incomplete_profile
        .functions
        .iter_mut()
        .find(|function| function.name == "helper")
        .expect("helper should exist");
    helper.checked_effects.clear();
    assert_malformed(
        &incomplete_profile,
        "complete checked effects are not required union ambient",
    );

    let finalizer = doriac::lower_source_to_mir(
        "finalizer-replacement.doria",
        r#"
class CleanupError implements Error
{
    function __construct(string $message) {}
}
class Payload {}

function value(): Payload throws CleanupError
{
    try { return new Payload(); } finally { throw new CleanupError("cleanup"); }
}

function main(): void
{
    try { let $unused = value(); } catch (CleanupError) {}
}
"#,
    )
    .expect("valid finalizer replacement source should lower");
    let mut missing_drop = finalizer;
    let case = missing_drop
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => plan
                .replacements
                .iter_mut()
                .flat_map(|replacement| &mut replacement.cases)
                .find(|case| case.dropped_payload.is_some()),
            _ => None,
        })
        .expect("return replacement should carry a pending payload plan");
    case.dropped_payload = None;
    assert_malformed(
        &missing_drop,
        "disagrees with the pending payload drop plan",
    );
}

#[test]
fn shared_validator_rejects_malformed_checked_calls_catches_and_carrier_ownership() {
    let source = include_str!("../../../examples/native/main_checked_error_catch.doria");
    let valid = doriac::lower_source_to_mir("checked-error-edges.doria", source)
        .expect("valid checked-error source should lower");

    let mut nonthrowing_callee = valid.clone();
    let Terminator::CheckedCall { function, .. } = checked_call_mut(&mut nonthrowing_callee) else {
        unreachable!()
    };
    *function = FunctionId(0);
    assert_malformed(
        &nonthrowing_callee,
        "checked call targets nonthrowing function",
    );

    let mut merged_edges = valid.clone();
    let Terminator::CheckedCall {
        success, failure, ..
    } = checked_call_mut(&mut merged_edges)
    else {
        unreachable!()
    };
    *failure = *success;
    assert_malformed(&merged_edges, "success and error edges are identical");

    let mut borrowed_error_slot = valid.clone();
    let error_local = {
        let Terminator::CheckedCall { error, .. } = checked_call_mut(&mut borrowed_error_slot)
        else {
            unreachable!()
        };
        *error
    };
    let main = borrowed_error_slot
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    main.locals[error_local.0].owned = false;
    assert_malformed(&borrowed_error_slot, "incompatible Error slot");

    let mut unknown_catch_descriptor = valid.clone();
    let switch = unknown_catch_descriptor
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .map(|block| &mut block.terminator)
        .find(|terminator| {
            matches!(
                terminator,
                Terminator::Branch {
                    condition: BoolExpression::NominalIs { .. },
                    ..
                }
            )
        })
        .expect("fixture should contain catch dispatch");
    let Terminator::Branch {
        condition: BoolExpression::NominalIs { local, .. },
        then_block,
        else_block,
    } = switch
    else {
        unreachable!()
    };
    *switch = Terminator::ErrorSwitch {
        error: *local,
        cases: vec![(mir::ErrorDescriptorId(99), *then_block)],
        fallback: *else_block,
    };
    assert_malformed(
        &unknown_catch_descriptor,
        "Error descriptor#99 does not exist",
    );

    let mut wrong_concrete_binding = valid.clone();
    let extraction = wrong_concrete_binding
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .flat_map(|block| &mut block.statements)
        .find(|statement| {
            matches!(
                statement,
                Statement::AssignLocal {
                    value: Rvalue::Class(mir::ClassExpression::InterfacePayload { .. }),
                    ..
                }
            )
        })
        .expect("class catch should extract the proven concrete object");
    let target = match extraction {
        Statement::AssignLocal { target, .. } => *target,
        _ => unreachable!(),
    };
    let main = wrong_concrete_binding
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    main.locals[target.0].ty = Type::ERROR;
    assert_malformed(&wrong_concrete_binding, "receives a mismatched rvalue");

    let mut ordinary_call = valid.clone();
    let main = ordinary_call
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    let block = main
        .blocks
        .iter_mut()
        .find(|block| matches!(block.terminator, Terminator::CheckedCall { .. }))
        .expect("main should contain a checked call");
    let Terminator::CheckedCall {
        function,
        args,
        success,
        span,
        ..
    } = block.terminator.clone()
    else {
        unreachable!()
    };
    block.statements.push(Statement::CallVoid {
        function,
        args,
        span,
    });
    block.terminator = Terminator::Jump(success);
    assert_malformed(&ordinary_call, "ordinary call targets throwing function");

    let mut nonthrowing_propagation = valid.clone();
    let fail = nonthrowing_propagation
        .functions
        .iter_mut()
        .find(|function| function.name == "fail")
        .expect("fail should exist");
    fail.required_checked_effects.clear();
    fail.ambient_checked_effects.clear();
    fail.checked_effects.clear();
    assert_malformed(
        &nonthrowing_propagation,
        "nonthrowing function propagates a checked Error",
    );
}

#[test]
fn shared_validator_rejects_malformed_checked_finalizer_and_construction_plans() {
    let finalizer_source =
        include_str!("../../../examples/native/main_checked_error_control_finalizers.doria");
    let valid_finalizer =
        doriac::lower_source_to_mir("checked-error-finalizers.doria", finalizer_source)
            .expect("valid checked-error finalizer source should lower");
    doriac::mir_validation::validate_program(&valid_finalizer)
        .expect("valid checked-error finalizer MIR should validate");

    let mut wrong_finalizer_carrier = valid_finalizer.clone();
    let checked_exit = wrong_finalizer_carrier
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => plan
                .exits
                .iter_mut()
                .find(|exit| matches!(exit.kind, mir::StructuredExitKind::CheckedError { .. })),
            _ => None,
        })
        .expect("fixture should contain a checked finalizer exit");
    checked_exit.kind = mir::StructuredExitKind::CheckedError { error: LocalId(1) };
    assert_malformed(
        &wrong_finalizer_carrier,
        "checked-error finalizer exit does not own an Error carrier",
    );

    let construction_source =
        include_str!("../../../examples/native/main_checked_error_constructor.doria");
    let valid_construction =
        doriac::lower_source_to_mir("checked-error-construction.doria", construction_source)
            .expect("valid checked construction should lower");
    doriac::mir_validation::validate_program(&valid_construction)
        .expect("valid checked construction MIR should validate");

    let mut merged_construct_edges = valid_construction.clone();
    let Terminator::CheckedConstruct {
        success, failure, ..
    } = checked_construct_mut(&mut merged_construct_edges)
    else {
        unreachable!()
    };
    *failure = *success;
    assert_malformed(
        &merged_construct_edges,
        "checked construction success and error edges are identical",
    );

    let mut wrong_constructor = valid_construction.clone();
    let Terminator::CheckedConstruct { constructor, .. } =
        checked_construct_mut(&mut wrong_constructor)
    else {
        unreachable!()
    };
    *constructor = FunctionId(0);
    assert_malformed(
        &wrong_constructor,
        "checked construction names the wrong class constructor",
    );

    let mut borrowed_construct_result = valid_construction.clone();
    let result_local = {
        let Terminator::CheckedConstruct { result, .. } =
            checked_construct_mut(&mut borrowed_construct_result)
        else {
            unreachable!()
        };
        *result
    };
    let main = borrowed_construct_result
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    main.locals[result_local.0].owned = false;
    assert_malformed(
        &borrowed_construct_result,
        "checked construction has an incompatible success slot",
    );
}

#[test]
fn shared_validator_rejects_malformed_match_dispatch_projection_and_result_plans() {
    let source = r#"
class Box { function __construct(int $value) {} }
enum CopyResult { case Empty; case Text(string $value); }
enum MoveResult { case Empty; case Value(Box $value); }
function copyLabel(CopyResult $result): string
{
    return match ($result) {
        CopyResult::Empty => "empty",
        CopyResult::Text($value) => $value,
    };
}
function moveLabel(MoveResult $result): string
{
    return match ($result) {
        MoveResult::Empty => "empty",
        MoveResult::Value($value) => "value {$value->value}",
    };
}
function mixedLabel(mixed $value): string
{
    return match ($value) { int $number => "{$number}", default => "other", };
}
function takeMove(take MoveResult $result): Box
{
    return match (take $result) {
        MoveResult::Value($value) if $value->value > 0 => $value,
        MoveResult::Value($value) => $value,
        MoveResult::Empty => new Box(0),
    };
}
function main(): void throws Doria\Std\Io\IoError
{
    echo copyLabel(CopyResult::Text("ready"));
    let $reach = function(MoveResult $result, mixed $value, take MoveResult $owned): void {
        let $moved = moveLabel($result);
        let $mixed = mixedLabel($value);
        let $taken = takeMove($owned);
    };
}
"#;
    let valid = doriac::lower_source_to_mir("stage28-validation.doria", source)
        .expect("valid match source should lower");
    doriac::mir_validation::validate_program(&valid).expect("valid match MIR should validate");

    let malformed = |program: &Program, expected: &str| {
        let error = doriac::mir_validation::validate_program(program)
            .err()
            .unwrap_or_else(|| panic!("malformed match MIR must be rejected: {expected}"));
        assert!(
            error.message.contains(expected),
            "expected {expected:?}, got {:?}",
            error.message
        );
    };

    let mut unknown_enum = valid.clone();
    let (source, unknown_ty) = {
        let Statement::BindPayloadEnumFields { source, ty, .. } =
            first_payload_binding(&mut unknown_enum, "copyLabel")
        else {
            unreachable!()
        };
        ty.id = EnumId(99);
        (*source, *ty)
    };
    let function = unknown_enum
        .functions
        .iter_mut()
        .find(|function| function.name == "copyLabel")
        .expect("copyLabel should exist");
    function.locals[source.0].ty = Type::PayloadEnum(unknown_ty);
    malformed(&unknown_enum, "enum#99");

    let mut unknown_case = valid.clone();
    let Statement::BindPayloadEnumFields { case, .. } =
        first_payload_binding(&mut unknown_case, "copyLabel")
    else {
        unreachable!()
    };
    case.index = 99;
    malformed(&unknown_case, "payload binding case does not exist");

    let mut wrong_enum_case = valid.clone();
    let Statement::BindPayloadEnumFields { case, .. } =
        first_payload_binding(&mut wrong_enum_case, "copyLabel")
    else {
        unreachable!()
    };
    *case = EnumCaseId {
        enum_id: EnumId(1),
        index: 1,
    };
    malformed(&wrong_enum_case, "payload binding case does not exist");

    let mut unit_projection = valid.clone();
    let Statement::BindPayloadEnumFields { case, .. } =
        first_payload_binding(&mut unit_projection, "copyLabel")
    else {
        unreachable!()
    };
    case.index = 0;
    malformed(
        &unit_projection,
        "payload binding arity does not match its case",
    );

    let mut wrong_field = valid.clone();
    let Statement::BindPayloadEnumFields { targets, .. } =
        first_payload_binding(&mut wrong_field, "copyLabel")
    else {
        unreachable!()
    };
    targets.pop();
    malformed(
        &wrong_field,
        "payload binding arity does not match its case",
    );

    let mut wrong_field_type = valid.clone();
    let function = wrong_field_type
        .functions
        .iter_mut()
        .find(|function| function.name == "copyLabel")
        .expect("copyLabel should exist");
    let target = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::BindPayloadEnumFields { targets, .. } => targets.first().copied(),
            _ => None,
        })
        .expect("payload target should exist");
    function.locals[target.0].ty = Type::Scalar(ScalarType::Bool);
    malformed(
        &wrong_field_type,
        "payload binding target has incompatible readonly copy/borrow ownership",
    );

    let mut move_marked_owned = valid.clone();
    let function = move_marked_owned
        .functions
        .iter_mut()
        .find(|function| function.name == "moveLabel")
        .expect("moveLabel should exist");
    let target = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::BindPayloadEnumFields { targets, .. } => targets.first().copied(),
            _ => None,
        })
        .expect("move payload target should exist");
    function.locals[target.0].owned = true;
    malformed(
        &move_marked_owned,
        "payload binding target has incompatible readonly copy/borrow ownership",
    );

    let mut no_case_proof = valid.clone();
    let function = no_case_proof
        .functions
        .iter_mut()
        .find(|function| function.name == "copyLabel")
        .expect("copyLabel should exist");
    let condition = function
        .blocks
        .iter_mut()
        .find_map(|block| match &mut block.terminator {
            Terminator::Branch {
                condition: BoolExpression::PayloadEnumIsCase { case, .. },
                ..
            } if case.index == 1 => Some(case),
            _ => None,
        })
        .expect("payload case test should exist");
    condition.index = 0;
    malformed(&no_case_proof, "without a dominating exact case proof");

    let mut nullable_mismatch = valid.clone();
    let Statement::BindPayloadEnumFields { nullable, .. } =
        first_payload_binding(&mut nullable_mismatch, "copyLabel")
    else {
        unreachable!()
    };
    *nullable = true;
    malformed(
        &nullable_mismatch,
        "payload binding source has an incompatible enum type",
    );

    let mut wrong_mixed_tag = valid.clone();
    let function = wrong_mixed_tag
        .functions
        .iter_mut()
        .find(|function| function.name == "mixedLabel")
        .expect("mixedLabel should exist");
    let tag = function
        .blocks
        .iter_mut()
        .find_map(|block| match &mut block.terminator {
            Terminator::Branch {
                condition: BoolExpression::MixedIs { tag, .. },
                ..
            } => Some(tag),
            _ => None,
        })
        .expect("mixed type test should exist");
    *tag = mir::MixedTag::String;
    malformed(&wrong_mixed_tag, "without a dominating exact `is` proof");

    let mut missing_result = valid.clone();
    let function = missing_result
        .functions
        .iter_mut()
        .find(|function| function.name == "copyLabel")
        .expect("copyLabel should exist");
    let (result, arm) = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { result, arms, .. } => Some((*result, arms[0])),
            _ => None,
        })
        .expect("match result plan should exist");
    function.blocks[arm.binding.0].statements.retain(
        |statement| !matches!(statement, Statement::AssignLocal { target, .. } if *target == result),
    );
    malformed(
        &missing_result,
        "reaches its merge with 0 result assignments",
    );

    let mut duplicate_result = valid.clone();
    let function = duplicate_result
        .functions
        .iter_mut()
        .find(|function| function.name == "copyLabel")
        .expect("copyLabel should exist");
    let (result, arm) = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { result, arms, .. } => Some((*result, arms[0])),
            _ => None,
        })
        .expect("match result plan should exist");
    let assignment = function.blocks[arm.binding.0]
        .statements
        .iter()
        .find(|statement| {
            matches!(statement, Statement::AssignLocal { target, .. } if *target == result)
        })
        .cloned()
        .expect("arm result assignment should exist");
    function.blocks[arm.binding.0].statements.push(assignment);
    malformed(
        &duplicate_result,
        "assigns its result more than once on one path",
    );

    let mut wrong_merge_type = valid.clone();
    let function = wrong_merge_type
        .functions
        .iter_mut()
        .find(|function| function.name == "copyLabel")
        .expect("copyLabel should exist");
    let result = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { result, .. } => Some(*result),
            _ => None,
        })
        .expect("match result plan should exist");
    function.locals[result.0].ty = Type::Scalar(ScalarType::Bool);
    malformed(&wrong_merge_type, "used as a string operand");

    let mut copy_marked_consumed = valid.clone();
    let function = copy_marked_consumed
        .functions
        .iter_mut()
        .find(|function| function.name == "copyLabel")
        .expect("copyLabel should exist");
    let mode = function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { mode, .. } => Some(mode),
            _ => None,
        })
        .expect("copy match result plan should exist");
    *mode = mir::MatchOwnershipMode::Consumed;
    malformed(
        &copy_marked_consumed,
        "consuming match must own a Move scrutinee temporary",
    );

    let mut wrong_selected_binding_mode = valid.clone();
    let function = wrong_selected_binding_mode
        .functions
        .iter_mut()
        .find(|function| function.name == "takeMove")
        .expect("takeMove should exist");
    let mode = function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { mode, .. } => Some(mode),
            _ => None,
        })
        .expect("consuming match result plan should exist");
    *mode = mir::MatchOwnershipMode::Borrowed;
    malformed(
        &wrong_selected_binding_mode,
        "payload match binding does not match its planned guard or arm mode",
    );

    let mut wrong_guard_binding_mode = valid.clone();
    let function = wrong_guard_binding_mode
        .functions
        .iter_mut()
        .find(|function| function.name == "takeMove")
        .expect("takeMove should exist");
    let statement = function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find(|statement| {
            matches!(
                statement,
                Statement::BindPayloadEnumFields {
                    mode: mir::MatchBindingMode::GuardView,
                    ..
                }
            )
        })
        .expect("guard payload view should exist");
    let Statement::BindPayloadEnumFields { mode, .. } = statement else {
        unreachable!()
    };
    *mode = mir::MatchBindingMode::BorrowedArm;
    malformed(
        &wrong_guard_binding_mode,
        "payload match binding does not match its planned guard or arm mode",
    );

    let mut guard_skips_binding = valid.clone();
    let function = guard_skips_binding
        .functions
        .iter_mut()
        .find(|function| function.name == "takeMove")
        .expect("takeMove should exist");
    let (guard, binding, merge) = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { arms, merge, .. } => arms
                .iter()
                .find_map(|arm| arm.guard.map(|guard| (guard, arm.binding, *merge))),
            _ => None,
        })
        .expect("guarded consuming arm should exist");
    let Terminator::Branch { then_block, .. } = &mut function.blocks[guard.0].terminator else {
        panic!("guard block should branch");
    };
    assert_eq!(*then_block, binding);
    *then_block = merge;
    malformed(
        &guard_skips_binding,
        "match guard must branch through a success path to its final binding block",
    );

    let mut duplicate_consumed_extraction = valid;
    let function = duplicate_consumed_extraction
        .functions
        .iter_mut()
        .find(|function| function.name == "takeMove")
        .expect("takeMove should exist");
    let binding = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { arms, .. } => arms
                .iter()
                .find(|arm| arm.guard.is_some())
                .map(|arm| arm.binding),
            _ => None,
        })
        .expect("guarded consuming binding block should exist");
    let extraction = function.blocks[binding.0]
        .statements
        .iter()
        .find(|statement| matches!(statement, Statement::BindPayloadEnumFields { .. }))
        .cloned()
        .expect("consumed payload extraction should exist");
    function.blocks[binding.0].statements.push(extraction);
    malformed(
        &duplicate_consumed_extraction,
        "without a dominating exact case proof",
    );
}

#[test]
fn shared_validator_accepts_negated_and_short_circuit_match_guard_cfgs() {
    let source = r#"
enum Value { case Number(int $number); }
function select(Value $value, bool $left, bool $right): int
{
    return match ($value) {
        Value::Number($number) if !$left => $number,
        Value::Number($number) if $left && $right => $number + 1,
        Value::Number($number) => $number + 2,
    };
}

function main(): void throws Doria\Std\Io\IoError
{
    echo select(Value::Number(1), false, true);
}
"#;
    let program = doriac::lower_source_to_mir("match-guard-cfg.doria", source)
        .expect("multi-block match guards should lower");
    doriac::mir_validation::validate_program(&program)
        .expect("multi-block match guard success paths should reach their binding blocks");
}

#[test]
fn shared_validator_accepts_checked_calls_in_match_guard_cfgs() {
    let source = r#"
enum Value { case Number(int $number); }
function mark(bool $selected): bool throws Doria\Std\Io\IoError
{
    echo "guard";
    return $selected;
}
function select(Value $value): int throws Doria\Std\Io\IoError
{
    return match ($value) {
        Value::Number($number) if mark(true) => $number,
        Value::Number($number) => $number + 1,
    };
}
function main(): void throws Doria\Std\Io\IoError
{
    echo select(Value::Number(41));
}
"#;
    let program = doriac::lower_source_to_mir("checked-match-guard-cfg.doria", source)
        .expect("checked calls inside match guards should lower");
    doriac::mir_validation::validate_program(&program)
        .expect("a checked guard's normal-success path should reach its binding block");

    let mut malformed = program;
    let function = malformed
        .functions
        .iter_mut()
        .find(|function| function.name == "select")
        .expect("select should exist");
    let (guard, binding, merge) = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::MatchResultPlan { arms, merge, .. } => arms
                .iter()
                .find_map(|arm| arm.guard.map(|guard| (guard, arm.binding, *merge))),
            _ => None,
        })
        .expect("guarded arm should exist");
    let Terminator::CheckedCall {
        success, failure, ..
    } = &mut function.blocks[guard.0].terminator
    else {
        panic!("guard block should contain the checked call");
    };
    *success = merge;
    *failure = binding;
    let error = doriac::mir_validation::validate_program(&malformed)
        .expect_err("a checked guard's failure edge must not prove a successful binding path");
    assert!(
        error
            .message
            .contains("match guard must branch through a success path to its final binding block"),
        "unexpected validation error: {error:?}"
    );
}

#[test]
fn shared_validator_rejects_malformed_enum_identity_and_projection_shapes() {
    let source = r#"
enum Status { case Draft; case Published; }
enum Other { case Draft; }
enum Priority: int { case Low = 1; case High = 10; }
enum Label: string { case Short = "short"; case Long = "long"; }
enum Payload { case Value(int $value); }
function main(): void
{
    Status $status = Status::Draft;
    Other $other = Other::Draft;
    bool $same = $status == Status::Draft;
    ?Status $nullable = Status::Draft;
    mixed $boxed = Status::Draft;
    int $priority = Priority::High->value;
    string $label = Label::Long->value;
    ?Priority $nullablePriority = Priority::High;
    ?int $nullablePriorityValue = $nullablePriority?->value;
    ?Label $nullableLabel = Label::Long;
    ?string $nullableLabelValue = $nullableLabel?->value;
}
"#;
    let valid = doriac::lower_source_to_mir("enum-validation.doria", source)
        .expect("valid enum source should lower");
    doriac::mir_validation::validate_program(&valid).expect("valid enum MIR should validate");

    let malformed = |program: &Program, expected: &str| {
        let error = doriac::mir_validation::validate_program(program)
            .expect_err("malformed enum MIR must stop before backend emission");
        assert!(
            error.message.contains(expected),
            "expected {expected:?}, got {:?}",
            error.message
        );
    };

    let mut unknown_enum = valid.clone();
    let value = enum_case_assignment(&mut unknown_enum, "status");
    value.enum_id = EnumId(99);
    value.case_id.enum_id = EnumId(99);
    malformed(&unknown_enum, "enum#99");

    let mut unknown_case = valid.clone();
    enum_case_assignment(&mut unknown_case, "status")
        .case_id
        .index = 99;
    malformed(&unknown_case, "enum case does not exist");

    let mut wrong_enum = valid.clone();
    enum_case_assignment(&mut wrong_enum, "status").case_id = EnumCaseId {
        enum_id: EnumId(1),
        index: 0,
    };
    malformed(&wrong_enum, "enum case identity names another enum");

    let mut payload_case = valid.clone();
    payload_case.enums[0].cases[0]
        .payload
        .push(doriac::mir::EnumPayloadDefinition {
            name: "value".to_string(),
            ty: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
        });
    // Keep storage valid so this fault exercises the scalar/aggregate mismatch.
    payload_case.enums[0].layout = doriac::enums::compute_enum_layout(
        EnumId(0),
        &[
            vec![doriac::enums::LayoutShape { size: 8, align: 8 }],
            vec![],
        ],
    )
    .unwrap();
    malformed(&payload_case, "represented as a scalar enum");

    let mut backing_on_unit = valid.clone();
    *assignment_rvalue(&mut backing_on_unit, "priority") =
        Rvalue::Value(ValueExpression::Integer(IntegerExpression::EnumBacking {
            enum_id: EnumId(0),
            value: Box::new(EnumExpression::Case(EnumValue {
                enum_id: EnumId(0),
                case_id: EnumCaseId {
                    enum_id: EnumId(0),
                    index: 0,
                },
            })),
        }));
    malformed(&backing_on_unit, "non-int-backed enum");

    let mut wrong_backing_result = valid.clone();
    wrong_backing_result.enums[2].backing_type = Some(EnumBackingType::String);
    for (index, case) in wrong_backing_result.enums[2].cases.iter_mut().enumerate() {
        case.backing_value = Some(EnumBackingValue::String(format!("value{index}")));
    }
    malformed(&wrong_backing_result, "non-int-backed enum");

    let mut wrong_nullable_integer_backing = valid.clone();
    let Rvalue::NullableScalar(NullableScalarExpression::EnumBacking { enum_id, .. }) =
        assignment_rvalue(&mut wrong_nullable_integer_backing, "nullablePriorityValue")
    else {
        panic!("expected nullable integer enum backing projection");
    };
    *enum_id = EnumId(3);
    malformed(&wrong_nullable_integer_backing, "non-int-backed enum");

    let mut wrong_nullable_string_backing = valid.clone();
    let Rvalue::NullableString(NullableStringExpression::EnumBacking { enum_id, .. }) =
        assignment_rvalue(&mut wrong_nullable_string_backing, "nullableLabelValue")
    else {
        panic!("expected nullable string enum backing projection");
    };
    *enum_id = EnumId(2);
    malformed(&wrong_nullable_string_backing, "non-string-backed enum");

    let mut different_equality = valid.clone();
    let Rvalue::Value(ValueExpression::Bool(BoolExpression::Compare { right, .. })) =
        assignment_rvalue(&mut different_equality, "same")
    else {
        panic!("expected enum equality assignment");
    };
    **right = ValueExpression::Enum(EnumExpression::Case(EnumValue {
        enum_id: EnumId(1),
        case_id: EnumCaseId {
            enum_id: EnumId(1),
            index: 0,
        },
    }));
    malformed(
        &different_equality,
        "comparison has enum#0 and enum#1 operands",
    );

    let mut nullable_payload = valid.clone();
    let Rvalue::NullableScalar(NullableScalarExpression::Value(ValueExpression::Enum(
        EnumExpression::Case(value),
    ))) = assignment_rvalue(&mut nullable_payload, "nullable")
    else {
        panic!("expected nullable enum assignment");
    };
    *value = EnumValue {
        enum_id: EnumId(1),
        case_id: EnumCaseId {
            enum_id: EnumId(1),
            index: 0,
        },
    };
    malformed(
        &nullable_payload,
        "nullable local local3 receives a mismatched rvalue",
    );

    let mut mixed_identity = valid;
    let Rvalue::Mixed(MixedExpression::BoxValue {
        value: ValueExpression::Enum(EnumExpression::Case(value)),
        ..
    }) = assignment_rvalue(&mut mixed_identity, "boxed")
    else {
        panic!("expected mixed enum box");
    };
    value.enum_id = EnumId(99);
    value.case_id.enum_id = EnumId(99);
    malformed(&mixed_identity, "enum#99");
}

#[test]
fn shared_validator_requires_a_dominating_proof_for_narrowed_payload_enum_locals() {
    let source = r#"
enum Coordinate { case Point(int $x, int $y); }
function getPoint(): ?Coordinate { return Coordinate::Point(20, 22); }
function main(): void
{
    ?Coordinate $point = getPoint();
    if ($point != null) {
        bool $same = $point == Coordinate::Point(20, 22);
    }
}
"#;
    let valid = doriac::lower_source_to_mir("nullable-payload-enum.doria", source)
        .expect("narrowed nullable payload enum should lower");
    doriac::mir_validation::validate_program(&valid)
        .expect("the null comparison should dominate the narrowed payload enum use");

    let mut malformed = valid;
    let condition = malformed.functions[malformed.entry.0]
        .blocks
        .iter_mut()
        .find_map(|block| match &mut block.terminator {
            Terminator::Branch {
                condition: condition @ BoolExpression::NullablePayloadEnumIsPresent(_),
                ..
            } => Some(condition),
            _ => None,
        })
        .expect("expected nullable guard branch");
    *condition = BoolExpression::Use {
        operand: Operand::Scalar(ScalarValue::Bool(true)),
    };

    let error = doriac::mir_validation::validate_program(&malformed)
        .expect_err("a narrowed payload enum use without its proof must be malformed MIR");
    assert!(
        error
            .message
            .contains("assumed non-null without a dominating presence proof"),
        "unexpected malformed nullable payload enum diagnostic: {}",
        error.message
    );
}

#[test]
fn writable_nullable_payload_enum_calls_invalidate_the_previous_presence_proof() {
    let source = r#"
enum Coordinate { case Point(int $x, int $y); }
function clear(writable ?Coordinate $point): void { $point = null; }
function main(): void {
    writable ?Coordinate $point = Coordinate::Point(20, 22);
    clear($point);
    if ($point != null) {
        bool $same = $point == Coordinate::Point(20, 22);
    }
}
"#;
    let mut program = doriac::lower_source_to_mir("nullable-enum-call-proof.doria", source)
        .expect("a writable call followed by a fresh presence check should lower");
    doriac::mir_validation::validate_program(&program).unwrap();
    let condition = program.functions[program.entry.0]
        .blocks
        .iter_mut()
        .find_map(|block| match &mut block.terminator {
            Terminator::Branch {
                condition: condition @ BoolExpression::NullablePayloadEnumIsPresent(_),
                ..
            } => Some(condition),
            _ => None,
        })
        .expect("expected a fresh nullable guard after the writable call");
    *condition = BoolExpression::Use {
        operand: Operand::Scalar(ScalarValue::Bool(true)),
    };
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("the writable call must invalidate the initializer's presence proof");
    assert!(
        error
            .message
            .contains("without a dominating presence proof"),
        "{error:?}"
    );
}

#[test]
fn shared_validator_requires_a_dominating_proof_for_narrowed_collection_locals() {
    let source = r#"
function first(?List<int> $values): int
{
    if ($values != null) { return countValues($values); }
    return 0;
}
function countValues(List<int> $values): int { return $values->count; }
function main(): void { echo "{first([42])}\n"; }
"#;
    let valid = doriac::lower_source_to_mir("nullable-collection.doria", source)
        .expect("narrowed nullable collection should lower");
    doriac::mir_validation::validate_program(&valid)
        .expect("the null comparison should dominate the narrowed collection use");

    let mut malformed = valid;
    let condition = malformed
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .find_map(|block| match &mut block.terminator {
            Terminator::Branch {
                condition: condition @ BoolExpression::NullableCollectionIsPresent(_),
                ..
            } => Some(condition),
            _ => None,
        })
        .expect("expected nullable collection guard branch");
    *condition = BoolExpression::Use {
        operand: Operand::Scalar(ScalarValue::Bool(true)),
    };

    let error = doriac::mir_validation::validate_program(&malformed)
        .expect_err("a narrowed collection use without its proof must be malformed MIR");
    assert!(error
        .message
        .contains("assumed non-null without a dominating presence proof"));
}

#[test]
fn shared_validator_rejects_malformed_stage28a_control_flow_plans() {
    let source = r#"
function choose(bool $ready): int
{
    return when ($ready): int { return 42; } else { return 0; };
}
function gated(bool $ready): void
{
    let writable $count = 0;
    given {
        let $limit = 2;
        $ready;
    } while ($count < $limit) {
        $count++;
        continue;
    }
}
function repeat(): void
{
    let writable $count = 0;
    do {
        $count++;
        if ($count < 2) { continue; }
    } while ($count < 3);
}
function main(): void throws Doria\Std\Io\IoError
{
    echo "{choose(true)}";
    let $reach = function(bool $ready): void { gated($ready); repeat(); };
}
"#;
    let valid = doriac::lower_source_to_mir("stage28a-validation.doria", source)
        .expect("valid Stage 28a source should lower");
    doriac::mir_validation::validate_program(&valid).expect("valid Stage 28a MIR should validate");

    let malformed = |program: &Program, expected: &str| {
        let error = doriac::mir_validation::validate_program(program)
            .expect_err("malformed Stage 28a MIR must stop before backend emission");
        assert!(
            error.message.contains(expected),
            "expected {expected:?}, got {:?}",
            error.message
        );
    };

    let mut missing_when_result = valid.clone();
    let function = missing_when_result
        .functions
        .iter_mut()
        .find(|function| function.name == "choose")
        .expect("choose should exist");
    let (result, branch) = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::When(plan)) => {
                Some((plan.result, plan.branches[0]))
            }
            _ => None,
        })
        .expect("when plan should exist");
    function.blocks[branch.0].statements.retain(
        |statement| !matches!(statement, Statement::AssignLocal { target, .. } if *target == result),
    );
    malformed(
        &missing_when_result,
        "when branch reaches its merge with 0 result assignments",
    );

    let mut when_yields_as_function_return = valid.clone();
    let function = when_yields_as_function_return
        .functions
        .iter_mut()
        .find(|function| function.name == "choose")
        .expect("choose should exist");
    let branch = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::When(plan)) => Some(plan.branches[0]),
            _ => None,
        })
        .expect("when plan should exist");
    function.blocks[branch.0].terminator = Terminator::Return(Rvalue::Value(
        ValueExpression::Integer(IntegerExpression::constant(
            IntegerValue::from_i128(IntegerType::Int64, 42).expect("42 is an int"),
        )),
    ));
    malformed(
        &when_yields_as_function_return,
        "when branch terminates before assigning and merging its result",
    );

    let mut when_ends_without_result_or_error = valid.clone();
    let function = when_ends_without_result_or_error
        .functions
        .iter_mut()
        .find(|function| function.name == "choose")
        .expect("choose should exist");
    let branch = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::When(plan)) => Some(plan.branches[0]),
            _ => None,
        })
        .expect("when plan should exist");
    function.blocks[branch.0].terminator = Terminator::Unreachable;
    malformed(
        &when_ends_without_result_or_error,
        "when branch cannot reach its result merge",
    );

    let mut wrong_when_ownership = valid.clone();
    let function = wrong_when_ownership
        .functions
        .iter_mut()
        .find(|function| function.name == "choose")
        .expect("choose should exist");
    let ownership = function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::When(plan)) => {
                Some(&mut plan.ownership)
            }
            _ => None,
        })
        .expect("when plan should exist");
    *ownership = mir::WhenResultOwnership::Owned;
    malformed(&wrong_when_ownership, "incompatible ownership");

    let mut non_bool_given_predicate = valid.clone();
    let function = non_bool_given_predicate
        .functions
        .iter_mut()
        .find(|function| function.name == "gated")
        .expect("gated should exist");
    let predicate = function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::Given(plan)) => {
                Some(&mut plan.predicates[0])
            }
            _ => None,
        })
        .expect("given plan should exist");
    predicate.ty = Type::Scalar(ScalarType::Integer(IntegerType::Int64));
    malformed(
        &non_bool_given_predicate,
        "given predicate does not have bool type",
    );

    let mut skipped_given_setup = valid.clone();
    let function = skipped_given_setup
        .functions
        .iter_mut()
        .find(|function| function.name == "gated")
        .expect("gated should exist");
    let plan = function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::Given(plan)) => Some(plan),
            _ => None,
        })
        .expect("given plan should exist");
    plan.setup_exit = plan
        .gate_failed
        .expect("given predicate has a false target");
    malformed(
        &skipped_given_setup,
        "given setup does not lead to its predicate phase",
    );

    let mut skipped_given_predicate = valid.clone();
    let function = skipped_given_predicate
        .functions
        .iter_mut()
        .find(|function| function.name == "gated")
        .expect("gated should exist");
    let (source, condition) = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::Given(plan)) => {
                Some((plan.continue_sources[0], plan.condition))
            }
            _ => None,
        })
        .expect("given plan should exist");
    function.blocks[source.0].terminator = Terminator::Jump(condition);
    malformed(
        &skipped_given_predicate,
        "given while continue skips predicate reevaluation",
    );

    let mut skipped_do_condition = valid.clone();
    let function = skipped_do_condition
        .functions
        .iter_mut()
        .find(|function| function.name == "repeat")
        .expect("repeat should exist");
    let (source, body) = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::DoWhile(plan)) => {
                Some((plan.continue_sources[0], plan.body))
            }
            _ => None,
        })
        .expect("do-while plan should exist");
    function.blocks[source.0].terminator = Terminator::Jump(body);
    malformed(
        &skipped_do_condition,
        "do-while continue does not target its condition",
    );

    let mut non_bool_do_condition = valid.clone();
    let function = non_bool_do_condition
        .functions
        .iter_mut()
        .find(|function| function.name == "repeat")
        .expect("repeat should exist");
    let plan = function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::DoWhile(plan)) => Some(plan),
            _ => None,
        })
        .expect("do-while plan should exist");
    plan.condition_type = Type::Scalar(ScalarType::Integer(IntegerType::Int64));
    malformed(
        &non_bool_do_condition,
        "do-while condition is not bool control flow between its body and exit",
    );
}

#[test]
fn enum_error_and_interface_fields_require_complete_carriers_including_nullable_fields() {
    let valid = doriac::lower_source_to_mir(
        "enum-interface-layout.doria",
        r#"
interface Source { function getValue(): int; }
class Item implements Source { function getValue(): int { return 1; } }
class Failure implements Error { function __construct(string $message) {} }
enum Packet {
    case Value(Error $failure, ?Error $optional, Source $source, ?Source $maybe);
}
function main(): void {
    let $packet = Packet::Value(new Failure("same"), null, new Item(), null);
}
"#,
    )
    .expect("Error and user-interface enum fields must have complete typed layouts");
    doriac::mir_validation::validate_program(&valid).unwrap();
    let index = valid
        .enums
        .iter()
        .position(|value| value.name == "Packet")
        .unwrap();
    let fields = &valid.enums[index].layout.cases[0].fields;
    assert_eq!(fields.len(), 4);
    for (field_index, field) in fields.iter().enumerate() {
        assert_eq!((field.size, field.align), (16, 8));
        let mut malformed = valid.clone();
        malformed.enums[index].layout.cases[0].fields[field_index].size = 8;
        let error = doriac::mir_validation::validate_program(&malformed).unwrap_err();
        assert!(
            error
                .message
                .contains("enum field layout cannot contain its typed value"),
            "{error:?}"
        );
    }
}

#[test]
fn shared_validator_rejects_malformed_payload_enum_shapes_and_transfer_modes() {
    let source = r#"
class Document {}
enum Pair { case Values(int $number, string $label); }
enum Coordinate { case Point(int $x, int $y); }
enum LoadResult { case Loaded(Document $document); }
function main(): void
{
    Pair $pair = Pair::Values(42, "answer");
    Pair $pairCopy = $pair;
    Coordinate $point = Coordinate::Point(20, 22);
    Document $document = new Document();
    LoadResult $result = LoadResult::Loaded($document);
    LoadResult $moved = $result;
}

"#;
    let valid = doriac::lower_source_to_mir("payload-enum-validation.doria", source)
        .expect("valid payload enum source should lower");
    doriac::mir_validation::validate_program(&valid)
        .expect("valid payload enum MIR should validate");

    let malformed = |program: &Program, expected: &str| {
        let error = doriac::mir_validation::validate_program(program)
            .expect_err("malformed payload enum MIR must stop before backend emission");
        assert!(
            error.message.contains(expected),
            "expected {expected:?}, got {:?}",
            error.message
        );
    };

    let mut wrong_field_count = valid.clone();
    let Rvalue::PayloadEnum(doriac::mir::PayloadEnumExpression::Construct { fields, .. }) =
        assignment_rvalue(&mut wrong_field_count, "pair")
    else {
        panic!("expected payload enum construction");
    };
    fields.pop();
    malformed(&wrong_field_count, "expects 2 fields, got 1");

    let mut wrong_field_order = valid.clone();
    let Rvalue::PayloadEnum(doriac::mir::PayloadEnumExpression::Construct { fields, .. }) =
        assignment_rvalue(&mut wrong_field_order, "pair")
    else {
        panic!("expected payload enum construction");
    };
    fields.swap(0, 1);
    malformed(&wrong_field_order, "field 1 has type string, expected int");

    let mut wrong_case = valid.clone();
    let Rvalue::PayloadEnum(doriac::mir::PayloadEnumExpression::Construct { case, .. }) =
        assignment_rvalue(&mut wrong_case, "pair")
    else {
        panic!("expected payload enum construction");
    };
    *case = EnumCaseId {
        enum_id: EnumId(1),
        index: 0,
    };
    malformed(&wrong_case, "uses another enum case");

    let mut wrong_layout = valid.clone();
    let pair_copy = assignment_rvalue(&mut wrong_layout, "pairCopy");
    let Rvalue::PayloadEnum(doriac::mir::PayloadEnumExpression::Use { ty, .. }) = pair_copy else {
        panic!("expected payload enum copy");
    };
    ty.size += 1;
    malformed(
        &wrong_layout,
        "payload enum local local1 receives a mismatched rvalue",
    );

    let mut copy_as_move = valid.clone();
    let pair_copy = assignment_rvalue(&mut copy_as_move, "pairCopy");
    let Rvalue::PayloadEnum(doriac::mir::PayloadEnumExpression::Use { mode, .. }) = pair_copy
    else {
        panic!("expected payload enum copy");
    };
    *mode = doriac::mir::PayloadEnumUseMode::Move;
    malformed(
        &copy_as_move,
        "copy payload enum is transferred instead of copied",
    );

    let mut move_as_copy = valid;
    let moved = assignment_rvalue(&mut move_as_copy, "moved");
    let Rvalue::PayloadEnum(doriac::mir::PayloadEnumExpression::Use { mode, .. }) = moved else {
        panic!("expected payload enum move");
    };
    *mode = doriac::mir::PayloadEnumUseMode::Copy;
    malformed(
        &move_as_copy,
        "move payload enum is copied instead of transferred",
    );
}

#[test]
fn collection_enum_reads_distinguish_copy_borrow_and_removal() {
    use doriac::mir::{PayloadEnumExpression, PayloadEnumPlace, PayloadEnumUseMode};
    let source = r#"
class Item {}
enum CopyPacket { case Value(int $value); }
enum MovePacket { case Value(Item $value); }
function main(): void {
    writable List<CopyPacket> $copies = [CopyPacket::Value(42)];
    CopyPacket $copied = $copies[0];
    CopyPacket $removedCopy = $copies->removeAt(0);
    writable List<MovePacket> $moves = [MovePacket::Value(new Item())];
    MovePacket $removedMove = $moves->removeAt(0);
}
"#;
    let valid = doriac::lower_source_to_mir("enum-removal.doria", source).unwrap();
    doriac::mir_validation::validate_program(&valid).unwrap();

    for name in ["removedCopy", "removedMove"] {
        let mut borrowed_removal = valid.clone();
        let Rvalue::PayloadEnum(PayloadEnumExpression::Use { mode, .. }) =
            assignment_rvalue(&mut borrowed_removal, name)
        else {
            panic!("expected enum removal");
        };
        *mode = PayloadEnumUseMode::Borrow;
        assert!(doriac::mir_validation::validate_program(&borrowed_removal)
            .unwrap_err()
            .message
            .contains("payload enum collection transfer mode disagrees with removal"));
    }

    let mut move_without_removal = valid;
    let Rvalue::PayloadEnum(PayloadEnumExpression::Use {
        place: PayloadEnumPlace::CollectionIndex { remove, .. },
        ..
    }) = assignment_rvalue(&mut move_without_removal, "removedMove")
    else {
        panic!("expected enum removal");
    };
    *remove = false;
    assert!(
        doriac::mir_validation::validate_program(&move_without_removal)
            .unwrap_err()
            .message
            .contains("payload enum collection transfer mode disagrees with removal")
    );
}

#[test]
fn optional_enum_reads_distinguish_copy_borrow_and_removal() {
    use doriac::mir::{NullablePayloadEnumExpression, PayloadEnumUseMode};
    let source = r#"
class Item {}
enum CopyPacket { case Value(string $value); }
enum MovePacket { case Value(Item $value); }
function main(): void {
    writable Dictionary<int, CopyPacket> $copies = [1 => CopyPacket::Value("a")];
    let $kept = $copies->get(1);
    let $removedCopy = $copies->remove(1);
    writable Dictionary<int, MovePacket> $moves = [1 => MovePacket::Value(new Item())];
    let $lent = $moves->get(1);
    let $removedMove = $moves->remove(1);
}
"#;
    let valid = doriac::lower_source_to_mir("optional-enum-read.doria", source).unwrap();
    doriac::mir_validation::validate_program(&valid).unwrap();

    // A kept Copy enum owns its contents after the entry is gone.
    for (name, expected, refused) in [
        ("kept", PayloadEnumUseMode::Copy, None),
        (
            "lent",
            PayloadEnumUseMode::Borrow,
            Some(PayloadEnumUseMode::Move),
        ),
        (
            "removedCopy",
            PayloadEnumUseMode::Copy,
            Some(PayloadEnumUseMode::Borrow),
        ),
        (
            "removedMove",
            PayloadEnumUseMode::Move,
            Some(PayloadEnumUseMode::Borrow),
        ),
    ] {
        let mut program = valid.clone();
        let Rvalue::NullablePayloadEnum(NullablePayloadEnumExpression::CollectionGet {
            mode, ..
        }) = assignment_rvalue(&mut program, name)
        else {
            panic!("expected an optional enum read for {name}");
        };
        assert_eq!(*mode, expected, "{name}");
        let Some(refused) = refused else { continue };
        *mode = refused;
        assert!(doriac::mir_validation::validate_program(&program)
            .unwrap_err()
            .message
            .contains("payload enum nullable access transfer mode disagrees with mutation"));
    }
}

fn assignment_rvalue<'a>(program: &'a mut Program, local_name: &str) -> &'a mut Rvalue {
    let function = &mut program.functions[program.entry.0];
    let local = function
        .locals
        .iter()
        .find(|local| local.name == local_name)
        .map(|local| local.id)
        .unwrap_or_else(|| panic!("missing local {local_name}"));
    function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::AssignLocal { target, value } if *target == local => Some(value),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing assignment for local {local_name}"))
}

fn enum_case_assignment<'a>(program: &'a mut Program, local_name: &str) -> &'a mut EnumValue {
    let Rvalue::Value(ValueExpression::Enum(EnumExpression::Case(value))) =
        assignment_rvalue(program, local_name)
    else {
        panic!("expected enum case assignment for {local_name}");
    };
    value
}

#[test]
fn shared_validator_rejects_malformed_finalizer_regions_and_exit_routes() {
    let source = r#"
function record(string $message): void
{
    try { echo $message; } catch (Doria\Std\Io\IoError) {}
}

function choose(): int
{
    if (true) {
        return 42;
    } finally {
        record("cleanup");
    }
    return 0;
}
function main(): void { record("{choose()}"); }
"#;
    let valid = doriac::lower_source_to_mir("finalizer-validation.doria", source)
        .expect("valid finalizer source should lower");
    doriac::mir_validation::validate_program(&valid).expect("valid finalizer MIR should validate");

    let malformed = |program: &Program, expected: &str| {
        let error = doriac::mir_validation::validate_program(program)
            .expect_err("malformed finalizer MIR must stop before backend emission");
        assert!(
            error.message.contains(expected),
            "expected {expected:?}, got {:?}",
            error.message
        );
    };

    let mutate_plan =
        |program: &mut mir::Program, mutate: &mut dyn FnMut(&mut mir::FinalizerRegionPlan)| {
            let plan = program
                .functions
                .iter_mut()
                .flat_map(|function| &mut function.blocks)
                .flat_map(|block| &mut block.statements)
                .find_map(|statement| match statement {
                    Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => Some(plan),
                    _ => None,
                })
                .expect("finalizer plan should exist");
            mutate(plan);
        };

    let mut unknown_parent = valid.clone();
    mutate_plan(&mut unknown_parent, &mut |plan| {
        plan.parent = Some(mir::FinalizerRegionId(999));
    });
    malformed(
        &unknown_parent,
        "finalizer region has an invalid lexical parent",
    );

    let mut wrong_anchor = valid.clone();
    mutate_plan(&mut wrong_anchor, &mut |plan| {
        plan.activation = plan.entry;
    });
    malformed(
        &wrong_anchor,
        "finalizer region is not anchored at its activation block",
    );

    let mut skipped_entry = valid.clone();
    let (function_id, source, continuation) = skipped_entry
        .functions
        .iter()
        .enumerate()
        .find_map(|(function_id, function)| {
            function.blocks.iter().find_map(|block| {
                block
                    .statements
                    .iter()
                    .find_map(|statement| match statement {
                        Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => plan
                            .exits
                            .first()
                            .map(|exit| (function_id, exit.sources[0], exit.continuation)),
                        _ => None,
                    })
            })
        })
        .expect("finalizer exit should exist");
    skipped_entry.functions[function_id].blocks[source.0].terminator =
        Terminator::Jump(continuation);
    malformed(
        &skipped_entry,
        "finalizer entry edges disagree with its structured-exit table",
    );

    let mut duplicate_source = valid.clone();
    mutate_plan(&mut duplicate_source, &mut |plan| {
        plan.exits.push(plan.exits[0].clone());
    });
    malformed(
        &duplicate_source,
        "finalizer region repeats a structured-exit source",
    );

    let mut wrong_dispatch = valid.clone();
    let (function_id, completion, activation) = wrong_dispatch
        .functions
        .iter()
        .enumerate()
        .find_map(|(function_id, function)| {
            function.blocks.iter().find_map(|block| {
                block
                    .statements
                    .iter()
                    .find_map(|statement| match statement {
                        Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => {
                            Some((function_id, plan.completion, plan.activation))
                        }
                        _ => None,
                    })
            })
        })
        .expect("finalizer plan should exist");
    wrong_dispatch.functions[function_id].blocks[completion.0].terminator =
        Terminator::Jump(activation);
    malformed(
        &wrong_dispatch,
        "finalizer completion does not select its final continuation",
    );

    let mut future_error = valid.clone();
    mutate_plan(&mut future_error, &mut |plan| {
        plan.exits[0].kind = mir::StructuredExitKind::CheckedError { error: LocalId(0) };
    });
    malformed(
        &future_error,
        "checked-error finalizer exit does not own an Error carrier",
    );

    let mut same_loop_continue = valid;
    mutate_plan(&mut same_loop_continue, &mut |plan| {
        plan.attachment = mir::FinalizerAttachment::While;
        plan.exits[0].kind = mir::StructuredExitKind::Continue;
    });
    malformed(
        &same_loop_continue,
        "same-loop continue incorrectly routes through its loop finalizer",
    );
}

#[test]
fn nested_finalizers_inside_finalizer_bodies_preserve_lexical_parentage() {
    let program = doriac::lower_source_to_mir(
        "nested-finalizer-parent.doria",
        r#"
function record(string $message): void
{
    try { echo $message; } catch (Doria\Std\Io\IoError) {}
}

function main(): void
{
    if (true) {
        record("outer body");
    } finally {
        if (true) {
            record("inner body");
        } finally {
            record("inner cleanup");
        }
    }
}
"#,
    )
    .expect("nested finalizers should lower");

    let plans = program
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main should exist")
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .filter_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::Finalizer(plan)) => Some(plan),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(plans.len(), 2);
    let outer = plans
        .iter()
        .find(|plan| plan.parent.is_none())
        .expect("outer finalizer should have no lexical parent");
    let inner = plans
        .iter()
        .find(|plan| plan.parent.is_some())
        .expect("inner finalizer should retain its lexical parent");
    assert_eq!(inner.parent, Some(outer.id));
}

#[test]
fn shared_validator_rejects_malformed_collection_clear_shapes() {
    let source = r#"
function main(): void
{
    writable List<int> $values = [1, 2];
    $values->clear();
}
"#;
    let valid = doriac::lower_source_to_mir("clear.doria", source)
        .expect("valid collection clear should lower");
    doriac::mir_validation::validate_program(&valid)
        .expect("valid collection clear MIR should validate");

    for kind in [CollectionKind::TypedArray, CollectionKind::Bytes] {
        let mut malformed = valid.clone();
        malformed.collection_types[0].kind = kind;
        let error = doriac::mir_validation::validate_program(&malformed)
            .expect_err("fixed and byte collections cannot be cleared");
        assert!(
            error.message.contains("collection"),
            "unexpected malformed clear diagnostic: {}",
            error.message
        );
    }

    let mut mismatched = valid.clone();
    mismatched.collection_types.push(CollectionType {
        id: CollectionTypeId(1),
        kind: CollectionKind::Set,
        key: None,
        value: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
        comparator: None,
    });
    let clear = mismatched.functions[0].blocks[0]
        .statements
        .iter_mut()
        .find_map(|statement| match statement {
            Statement::CollectionClear {
                collection_type, ..
            } => Some(collection_type),
            _ => None,
        })
        .expect("clear statement should exist");
    *clear = CollectionTypeId(1);
    assert!(doriac::mir_validation::validate_program(&mismatched)
        .expect_err("clear type identity must match the receiver")
        .message
        .contains("type mismatch"));

    let local = valid.functions[0].blocks[0]
        .statements
        .iter()
        .find_map(|statement| match statement {
            Statement::CollectionClear { collection, .. } => Some(*collection),
            _ => None,
        })
        .expect("clear statement should exist");

    let mut nullable = valid.clone();
    nullable.functions[0].locals[local.0].ty = Type::NullableCollection(CollectionTypeId(0));
    doriac::mir_validation::validate_program(&nullable)
        .expect_err("clear requires a proven-present receiver");

    let mut scalar = valid.clone();
    scalar.functions[0].locals[local.0].ty = Type::Scalar(ScalarType::Integer(IntegerType::Int64));
    doriac::mir_validation::validate_program(&scalar)
        .expect_err("clear requires a collection receiver");

    let mut readonly = valid;
    readonly.functions[0].locals[local.0].writable = false;
    doriac::mir_validation::validate_program(&readonly)
        .expect_err("clear requires a writable local");
}

#[test]
fn shared_validator_rejects_malformed_list_index_of_shapes() {
    let source = r#"
function main(): void
{
    List<int> $values = [1, 2];
    ?int $position = $values->indexOf(2);
}
"#;

    let mut wrong_receiver =
        doriac::lower_source_to_mir("index-of.doria", source).expect("valid indexOf should lower");
    wrong_receiver.collection_types[0].kind = CollectionKind::Set;
    assert!(doriac::mir_validation::validate_program(&wrong_receiver)
        .expect_err("indexOf on a non-list must be malformed")
        .message
        .contains("List::indexOf"));

    let mut wrong_probe =
        doriac::lower_source_to_mir("index-of.doria", source).expect("valid indexOf should lower");
    let entry = wrong_probe.entry.0;
    let expression = wrong_probe.functions[entry].blocks[0]
        .statements
        .iter_mut()
        .find_map(|statement| match statement {
            Statement::AssignLocal {
                value:
                    Rvalue::NullableScalar(NullableScalarExpression::CollectionIndexOf {
                        value, ..
                    }),
                ..
            } => Some(value),
            _ => None,
        })
        .expect("indexOf assignment should be present");
    **expression = Rvalue::String(StringExpression::Literal("wrong".to_string()));
    assert!(doriac::mir_validation::validate_program(&wrong_probe)
        .expect_err("indexOf with a wrong probe type must be malformed")
        .message
        .contains("argument type"));

    let mut wrong_result =
        doriac::lower_source_to_mir("index-of.doria", source).expect("valid indexOf should lower");
    let entry = wrong_result.entry.0;
    let target = wrong_result.functions[entry].blocks[0]
        .statements
        .iter()
        .find_map(|statement| match statement {
            Statement::AssignLocal {
                target,
                value: Rvalue::NullableScalar(NullableScalarExpression::CollectionIndexOf { .. }),
            } => Some(*target),
            _ => None,
        })
        .expect("indexOf assignment should be present");
    wrong_result.functions[entry].locals[target.0].ty =
        Type::Scalar(ScalarType::Integer(IntegerType::Int64));
    assert!(doriac::mir_validation::validate_program(&wrong_result)
        .expect_err("indexOf into non-nullable int must be malformed")
        .message
        .contains("nullable"));
}

#[test]
fn shared_validator_rejects_malformed_slice_three_membership_shapes() {
    let source = r#"
function main(): void
{
    Dictionary<string, int> $values = ["one" => 1];
    bool $found = $values->containsValue(1);
}
"#;
    let mut wrong_receiver = doriac::lower_source_to_mir("contains-value.doria", source)
        .expect("valid containsValue should lower");
    let entry = wrong_receiver.entry.0;
    let collection = wrong_receiver.functions[entry].blocks[0]
        .statements
        .iter()
        .find_map(|statement| match statement {
            Statement::AssignLocal {
                value:
                    Rvalue::Value(ValueExpression::Bool(BoolExpression::CollectionHas {
                        collection,
                        op: CollectionMembershipOp::ContainsValue,
                        ..
                    })),
                ..
            } => Some(*collection),
            _ => None,
        })
        .expect("containsValue assignment should be present");
    wrong_receiver.functions[entry].blocks[0]
        .statements
        .retain(|statement| {
            !matches!(statement, Statement::AssignLocal { target, .. } if *target == collection)
        });
    wrong_receiver.collection_types[0].kind = CollectionKind::List;
    wrong_receiver.collection_types[0].key = None;
    assert!(doriac::mir_validation::validate_program(&wrong_receiver)
        .expect_err("containsValue on a non-map must be malformed")
        .message
        .contains("collection kind"));

    let mut wrong_axis_type = doriac::lower_source_to_mir("contains-value.doria", source)
        .expect("valid containsValue should lower");
    let entry = wrong_axis_type.entry.0;
    let value = wrong_axis_type.functions[entry].blocks[0]
        .statements
        .iter_mut()
        .find_map(|statement| match statement {
            Statement::AssignLocal {
                value:
                    Rvalue::Value(ValueExpression::Bool(BoolExpression::CollectionHas {
                        value,
                        op: CollectionMembershipOp::ContainsValue,
                        ..
                    })),
                ..
            } => Some(value),
            _ => None,
        })
        .expect("containsValue assignment should be present");
    **value = Rvalue::String(StringExpression::Literal("one".to_string()));
    assert!(doriac::mir_validation::validate_program(&wrong_axis_type)
        .expect_err("containsValue must validate against the value axis")
        .message
        .contains("argument type"));

    let remove_source = r#"
function main(): void
{
    writable List<int> $values = [1, 2];
    bool $removed = $values->remove(1);
}
"#;
    let mut readonly_remove = doriac::lower_source_to_mir("list-remove.doria", remove_source)
        .expect("valid writable List::remove should lower");
    let entry = readonly_remove.entry.0;
    let collection = readonly_remove.functions[entry].blocks[0]
        .statements
        .iter()
        .find_map(|statement| match statement {
            Statement::AssignLocal {
                value:
                    Rvalue::Value(ValueExpression::Bool(BoolExpression::CollectionHas {
                        collection,
                        op: CollectionMembershipOp::Remove,
                        ..
                    })),
                ..
            } => Some(*collection),
            _ => None,
        })
        .expect("List::remove assignment should be present");
    readonly_remove.functions[entry].locals[collection.0].writable = false;
    assert!(doriac::mir_validation::validate_program(&readonly_remove)
        .expect_err("remove against a readonly MIR place must be malformed")
        .message
        .contains("readonly"));
}

#[test]
fn shared_validator_rejects_set_endpoint_access_on_an_invalid_receiver() {
    let source = r#"
function main(): void
{
    Set<int> $values = Set::from([1]);
    ?int $first = $values->first;
}
"#;
    let mut program = doriac::lower_source_to_mir("set-first.doria", source)
        .expect("valid Set::first should lower");
    program.collection_types[0].kind = CollectionKind::TypedArray;
    assert!(doriac::mir_validation::validate_program(&program)
        .expect_err("set endpoint MIR on another receiver must be malformed")
        .message
        .contains("nullable collection access type mismatch"));
}

#[test]
fn shared_validator_rejects_mixed_width_float_binary_operands() {
    let mut program = valid_void_program();
    program.functions.push(Function {
        id: FunctionId(1),
        name: "mixedWidth".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: Vec::new(),
        parameter_modes: Vec::new(),
        return_type: ReturnType::Value(Type::Scalar(ScalarType::Float(FloatType::Float64))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: Vec::new(),
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: Vec::new(),
            terminator: Terminator::Return(Rvalue::Value(ValueExpression::Float(
                FloatExpression::Binary {
                    ty: FloatType::Float64,
                    op: FloatBinaryOp::Add,
                    left: Box::new(FloatExpression::constant(FloatValue::from_f32(1.0))),
                    right: Box::new(FloatExpression::constant(FloatValue::from_f64(2.0))),
                },
            ))),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("mixed-width float operands must be rejected");
    assert!(error
        .message
        .contains("float binary expression has float32 and float operands"));
}

#[test]
fn shared_validator_rejects_noncanonical_bool_operands() {
    let mut program = valid_void_program();
    program.functions[0].blocks[0].terminator = Terminator::Branch {
        condition: doriac::mir::BoolExpression::Use {
            operand: Operand::Scalar(ScalarValue::Integer(IntegerValue::from_bits(
                IntegerType::Int64,
                1,
            ))),
        },
        then_block: BlockId(0),
        else_block: BlockId(0),
    };

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("integer truthiness must not enter native backends");
    assert!(error
        .message
        .contains("bool expression contains a non-bool constant"));
}

/// The bool and float operand surfaces are validated by exhaustive matches, so
/// every `Operand` variant a scalar element read can produce has to be listed.
/// A catch-all arm here reported well-formed reads as malformed MIR: first for
/// `bool` collection elements, then — identically shaped — for `float`
/// collection elements and `float` statics.
#[test]
fn shared_validator_accepts_every_scalar_element_read_operand() {
    let program = doriac::lower_source_to_mir(
        "scalar-element-reads.doria",
        r#"
class Ratios
{
    static float $wide = 2.5;
    static float32 $narrow = 1.25;
    static bool $on = true;
}

function main(): void throws Doria\Std\Io\IoError
{
    float[] $array = [2.5, 1.5];
    float $bound = $array[0];
    float $sum = $array[0] + 1.0;
    echo "{$bound}{$sum}{$array[1]}\n";
    if ($array[0] > 1.0) {
        echo "ordered\n";
    }

    float32[] $narrow = [2.5, 1.5];
    float32 $narrowBound = $narrow[0];
    echo "{$narrowBound}\n";

    List<float> $list = [3.5];
    Dictionary<int, float> $dictionary = [1 => 6.5];
    echo "{$list[0]}{$dictionary[1]}\n";

    bool[] $flags = [true, false];
    if ($flags[0]) {
        echo "flag\n";
    }

    float $staticWide = Ratios::wide;
    float32 $staticNarrow = Ratios::narrow;
    if (Ratios::on) {
        echo "{$staticWide}{$staticNarrow}\n";
    }
}
"#,
    )
    .expect("scalar element and static reads must lower");

    doriac::mir_validation::validate_program(&program)
        .expect("scalar element and static reads must pass shared MIR validation");
}

#[test]
fn shared_validator_rejects_a_float_element_read_of_another_type() {
    let mut program = valid_void_program();
    let collection = CollectionTypeId(0);
    program.collection_types.push(CollectionType {
        id: collection,
        kind: CollectionKind::TypedArray,
        key: None,
        value: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
        comparator: None,
    });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "first".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: Vec::new(),
        parameter_modes: Vec::new(),
        return_type: ReturnType::Value(Type::Scalar(ScalarType::Float(FloatType::Float64))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![Local {
            id: LocalId(0),
            name: "numbers".to_string(),
            ty: Type::Collection(collection),
            writable: false,
            owned: true,
            synthetic: false,
            binding: None,
        }],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: Vec::new(),
            terminator: Terminator::Return(Rvalue::Value(ValueExpression::Float(
                FloatExpression::Use {
                    ty: FloatType::Float64,
                    operand: Operand::CollectionIndex {
                        index_span: Default::default(),
                        positional: true,
                        collection: LocalId(0),
                        index: Box::new(Rvalue::Value(ValueExpression::Integer(
                            IntegerExpression::constant(IntegerValue::from_bits(
                                IntegerType::Int64,
                                0,
                            )),
                        ))),
                        remove: false,
                    },
                },
            ))),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an int element must not be read as a float");
    assert!(
        error.message.contains("float index element type mismatch"),
        "unexpected validation message: {}",
        error.message
    );
}

#[test]
fn shared_validator_enforces_grouped_local_invariants() {
    let mut valid = valid_void_program();
    valid.functions[0].locals = (0..2)
        .map(|index| Local {
            id: LocalId(index),
            name: format!("value{index}"),
            ty: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
            writable: false,
            owned: false,
            synthetic: false,
            binding: None,
        })
        .collect();
    valid.functions[0].blocks[0].statements = vec![Statement::AssignLocalGroup {
        targets: vec![LocalId(0), LocalId(1)],
        value: Rvalue::Value(ValueExpression::Integer(IntegerExpression::constant(
            IntegerValue::from_bits(IntegerType::Int64, 1),
        ))),
    }];
    doriac::mir_validation::validate_program(&valid)
        .expect("a canonical Copy-valued local group should validate");

    for (targets, expected) in [
        (vec![LocalId(0)], "at least two targets"),
        (vec![LocalId(0), LocalId(0)], "repeats local0"),
        (vec![LocalId(1), LocalId(0)], "follow declaration order"),
    ] {
        let mut malformed = valid.clone();
        let Statement::AssignLocalGroup {
            targets: actual, ..
        } = &mut malformed.functions[0].blocks[0].statements[0]
        else {
            unreachable!()
        };
        *actual = targets;
        let error = doriac::mir_validation::validate_program(&malformed)
            .expect_err("malformed grouped assignment must be rejected");
        assert!(error.message.contains(expected), "{}", error.message);
    }
}

#[test]
fn shared_validator_rejects_malformed_string_intrinsic_signatures() {
    let malformed = [
        StringIntrinsicCall {
            kind: StringIntrinsicKind::Trim,
            args: vec![],
            result: Type::String,
            span: Default::default(),
            argument_spans: Vec::new(),
        },
        StringIntrinsicCall {
            kind: StringIntrinsicKind::Repeat,
            args: vec![
                Rvalue::String(StringExpression::Literal("x".to_string())),
                Rvalue::String(StringExpression::Literal("2".to_string())),
            ],
            result: Type::String,
            span: Default::default(),
            argument_spans: Vec::new(),
        },
        StringIntrinsicCall {
            kind: StringIntrinsicKind::Upper,
            args: vec![Rvalue::String(StringExpression::Literal("x".to_string()))],
            result: Type::Scalar(ScalarType::Bool),
            span: Default::default(),
            argument_spans: Vec::new(),
        },
        StringIntrinsicCall {
            kind: StringIntrinsicKind::LowerFirst,
            args: vec![Rvalue::String(StringExpression::Literal("x".to_string()))],
            result: Type::Scalar(ScalarType::Bool),
            span: Default::default(),
            argument_spans: Vec::new(),
        },
        StringIntrinsicCall {
            kind: StringIntrinsicKind::ContainsIgnoreCase,
            args: vec![Rvalue::String(StringExpression::Literal("x".to_string()))],
            result: Type::Scalar(ScalarType::Bool),
            span: Default::default(),
            argument_spans: Vec::new(),
        },
        StringIntrinsicCall {
            kind: StringIntrinsicKind::IndexOfIgnoreCase,
            args: vec![
                Rvalue::String(StringExpression::Literal("x".to_string())),
                Rvalue::String(StringExpression::Literal("x".to_string())),
            ],
            result: Type::String,
            span: Default::default(),
            argument_spans: Vec::new(),
        },
        StringIntrinsicCall {
            kind: StringIntrinsicKind::CountOccurrences,
            args: vec![
                Rvalue::String(StringExpression::Literal("x".to_string())),
                Rvalue::String(StringExpression::Literal("x".to_string())),
            ],
            result: Type::Scalar(ScalarType::Bool),
            span: Default::default(),
            argument_spans: Vec::new(),
        },
    ];

    for call in malformed {
        let mut program = valid_void_program();
        program.functions[0].blocks[0]
            .statements
            .push(Statement::EchoString(StringExpression::Intrinsic(
                Box::new(call),
            )));
        let error = doriac::mir_validation::validate_program(&program)
            .expect_err("malformed String intrinsic signatures must be rejected");
        assert!(error.message.contains("String "));
    }
}

#[test]
fn shared_validator_rejects_confused_string_intrinsic_collection_shapes() {
    let mut program = valid_void_program();
    program.collection_types.push(CollectionType {
        id: CollectionTypeId(0),
        kind: CollectionKind::List,
        key: None,
        value: Type::String,
        comparator: None,
    });
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "bytes".to_string(),
        ty: Type::Collection(CollectionTypeId(0)),
        writable: false,
        synthetic: true,
        binding: None,
        owned: true,
    });
    program.functions[0].blocks[0].statements = vec![
        Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Collection(CollectionExpression::StringIntrinsic {
                collection: CollectionTypeId(0),
                call: Box::new(StringIntrinsicCall {
                    kind: StringIntrinsicKind::ToBytes,
                    args: vec![Rvalue::String(StringExpression::Literal("x".to_string()))],
                    result: Type::Collection(CollectionTypeId(0)),
                    span: Default::default(),
                    argument_spans: Vec::new(),
                }),
            }),
        },
        Statement::DropCollection {
            local: LocalId(0),
            collection: CollectionTypeId(0),
        },
    ];

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("String bytes must not masquerade as List<string>");
    assert!(error.message.contains("wrong shape"));
}

/// The line readers' private operations take a borrowed byte buffer and two
/// positions, and each has one result type.
#[test]
fn shared_validator_rejects_malformed_line_operations() {
    let program = |kind: CollectionKind, element: Type, call: StringIntrinsicCall| {
        let mut program = valid_void_program();
        program.collection_types.push(CollectionType {
            id: CollectionTypeId(0),
            kind,
            key: None,
            value: element,
            comparator: None,
        });
        let local = |id, name: &str, ty, owned| Local {
            id: LocalId(id),
            name: name.to_string(),
            ty,
            writable: false,
            synthetic: true,
            binding: None,
            owned,
        };
        let nullable = call.kind == StringIntrinsicKind::TextAt;
        let int = Type::Scalar(ScalarType::Integer(IntegerType::Int64));
        program.functions[0].locals = vec![
            local(0, "buffer", Type::Collection(CollectionTypeId(0)), true),
            local(
                1,
                "found",
                if nullable { Type::NullableString } else { int },
                nullable,
            ),
        ];
        let value = if nullable {
            Rvalue::NullableString(NullableStringExpression::Intrinsic(Box::new(call)))
        } else {
            Rvalue::Value(ValueExpression::Integer(IntegerExpression::Use {
                ty: IntegerType::Int64,
                operand: Operand::StringIntrinsic(Box::new(call)),
            }))
        };
        program.functions[0].blocks[0].statements = vec![
            Statement::AssignLocal {
                target: LocalId(0),
                value: Rvalue::Collection(CollectionExpression::Literal {
                    collection: CollectionTypeId(0),
                    entries: vec![],
                }),
            },
            Statement::AssignLocal {
                target: LocalId(1),
                value,
            },
        ];
        program
    };
    let byte = Type::Scalar(ScalarType::Integer(IntegerType::UInt8));
    let int = Type::Scalar(ScalarType::Integer(IntegerType::Int64));
    let buffer = |transfer| {
        Rvalue::Collection(CollectionExpression::Local {
            collection: CollectionTypeId(0),
            local: LocalId(0),
            transfer,
            assume_non_null: false,
        })
    };
    let position = || {
        Rvalue::Value(ValueExpression::Integer(IntegerExpression::Use {
            ty: IntegerType::Int64,
            operand: Operand::Scalar(ScalarValue::Integer(
                IntegerValue::from_i128(IntegerType::Int64, 0).unwrap(),
            )),
        }))
    };
    let text = || Rvalue::String(StringExpression::Literal("x".to_string()));
    for (kind, result) in [
        (StringIntrinsicKind::TextAt, Type::NullableString),
        (StringIntrinsicKind::LineEnd, int),
    ] {
        let call = |args, result| StringIntrinsicCall {
            kind,
            args,
            result,
            span: Default::default(),
            argument_spans: Vec::new(),
        };
        let bytes = CollectionKind::Bytes;
        for (program, expected) in [
            (
                program(bytes, byte, call(vec![buffer(false), position()], result)),
                "expects 3 arguments",
            ),
            (
                program(
                    bytes,
                    byte,
                    call(vec![buffer(false), position(), text()], result),
                ),
                "has a position of type string",
            ),
            (
                program(
                    bytes,
                    byte,
                    call(vec![buffer(true), position(), position()], result),
                ),
                "borrowed collection",
            ),
            (
                program(
                    CollectionKind::List,
                    Type::String,
                    call(vec![buffer(false), position(), position()], result),
                ),
                "wrong shape",
            ),
            (
                program(
                    bytes,
                    byte,
                    call(vec![buffer(false), position(), position()], Type::String),
                ),
                "expected",
            ),
        ] {
            let error = doriac::mir_validation::validate_program(&program)
                .expect_err("a malformed line operation must be rejected");
            assert!(error.message.contains(expected), "{}", error.message);
        }
    }
}

#[test]
fn shared_validator_rejects_wrong_nullable_string_intrinsic_representation() {
    let mut program = valid_void_program();
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "found".to_string(),
        ty: Type::NullableString,
        writable: false,
        synthetic: true,
        binding: None,
        owned: true,
    });
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::NullableString(NullableStringExpression::Intrinsic(Box::new(
                StringIntrinsicCall {
                    kind: StringIntrinsicKind::IndexOf,
                    args: vec![
                        Rvalue::String(StringExpression::Literal("text".to_string())),
                        Rvalue::String(StringExpression::Literal("needle".to_string())),
                    ],
                    result: Type::NullableString,
                    span: Default::default(),
                    argument_spans: Vec::new(),
                },
            ))),
        });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("String search must use the nullable integer representation");
    assert!(error.message.contains("expected ?int"));
}

#[test]
fn shared_validator_rejects_consuming_string_intrinsic_collection_inputs() {
    let mut program = valid_void_program();
    program.collection_types.push(CollectionType {
        id: CollectionTypeId(0),
        kind: CollectionKind::List,
        key: None,
        value: Type::String,
        comparator: None,
    });
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "parts".to_string(),
        ty: Type::Collection(CollectionTypeId(0)),
        writable: false,
        synthetic: false,
        binding: None,
        owned: true,
    });
    program.functions[0].blocks[0].statements = vec![
        Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Collection(CollectionExpression::Literal {
                collection: CollectionTypeId(0),
                entries: vec![],
            }),
        },
        Statement::EchoString(StringExpression::Intrinsic(Box::new(StringIntrinsicCall {
            kind: StringIntrinsicKind::Join,
            args: vec![
                Rvalue::String(StringExpression::Literal(",".to_string())),
                Rvalue::Collection(CollectionExpression::Local {
                    collection: CollectionTypeId(0),
                    local: LocalId(0),
                    transfer: true,
                    assume_non_null: false,
                }),
            ],
            result: Type::String,
            span: Default::default(),
            argument_spans: Vec::new(),
        }))),
    ];

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("String::join must borrow rather than consume List<string>");
    assert!(error.message.contains("borrowed collection"));
}

#[test]
fn shared_validator_rejects_writable_access_projection_from_a_strong_handle() {
    let source = r#"
class Value
{
    writable int $number = 0;
}

function main(): void
{
    let $shared = new WritableSharedReference(new Value());
    let writable $access = $shared->acquireWritableAccess();
    $access->number = 1;
}
"#;
    let mut program = doriac::lower_source_to_mir("malformed-writable-access.doria", source)
        .expect("valid writable access should lower");
    let main = program
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    let access = main
        .locals
        .iter()
        .find(|local| local.name == "access")
        .expect("access local should exist")
        .id;
    let payload = match main
        .locals
        .iter()
        .find(|local| local.id == access)
        .expect("access local should exist")
        .ty
    {
        Type::WritableSharedReferenceAccess(payload) => payload,
        other => panic!("expected writable access, got {other}"),
    };
    main.locals[access.0].ty = Type::WritableSharedReference(payload);

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a strong handle cannot stand in for an access object");
    assert!(error.message.contains("mismatched shared-handle rvalue"));
}

/// The statements of `main` that form the views `store` writes through, taken
/// out of the program so that a test can form them too early.
fn take_views_of_store(
    program: &mut doriac::mir::Program,
    property: &str,
) -> Vec<doriac::mir::Statement> {
    let named = |program: &doriac::mir::Program, id: doriac::class_layout::PropertyId| {
        program.classes[id.class.0].properties[id.index].name == property
    };
    let main = program
        .functions
        .iter()
        .position(|function| function.name == "main")
        .expect("main should exist");
    let (block, store) = program.functions[main]
        .blocks
        .iter()
        .enumerate()
        .find_map(|(block, contents)| {
            contents
                .statements
                .iter()
                .position(|statement| {
                    matches!(statement, Statement::AssignProperty { property, .. }
                        if named(program, *property))
                })
                .map(|store| (block, store))
        })
        .expect("the store should exist");
    let Statement::AssignProperty { object, .. } =
        program.functions[main].blocks[block].statements[store]
    else {
        unreachable!()
    };
    let mut wanted = vec![object];
    let mut views = Vec::new();
    while let Some(view) = wanted.pop() {
        let statements = &mut program.functions[main].blocks[block].statements;
        let Some(index) = statements.iter().position(|statement| {
            matches!(statement, Statement::AssignLocal { target, value: Rvalue::Class(_) }
                if *target == view)
        }) else {
            continue;
        };
        let statement = statements.remove(index);
        if let Statement::AssignLocal {
            value: Rvalue::Class(ClassExpression::Property { object, .. }),
            ..
        } = &statement
        {
            wanted.push(*object);
        }
        views.insert(0, statement);
    }
    assert!(!views.is_empty(), "the store writes through a view");
    views
}

#[test]
fn properties_of_a_shared_object_stay_exact_only_while_its_lease_is_unchanged() {
    const SOURCE: &str = r#"
class Label { function __construct(writable string $text) {} }
class Counter
{
    writable int $value = 1;
    writable int $step = 2;
    writable Label $label = new Label("a");
}
function lease(
    writable WritableSharedReferenceAccess<Counter> $current,
    take WritableSharedReferenceAccess<Counter> $next,
): void {
    $current = $next;
}
function main(): void
{
    let $first = new WritableSharedReference(new Counter());
    let $second = new WritableSharedReference(new Counter());
    let writable $access = $first->acquireWritableAccess();
    $access->value = $access->value + $access->step;
    BETWEEN
    STORE
}
"#;
    for (between, store, property) in [
        // Another lease: the view would write to an object nobody holds.
        (
            "lease($access, $second->acquireWritableAccess());",
            "$access->step = 3;",
            "step",
        ),
        (
            "$access = $second->acquireWritableAccess();",
            "$access->step = 3;",
            "step",
        ),
        // The object that holds the destination is replaced.
        (
            "$access->label = new Label(\"b\");",
            "$access->label->text = \"c\";",
            "text",
        ),
    ] {
        let source = SOURCE.replace("BETWEEN", between).replace("STORE", store);
        let mut program = doriac::lower_source_to_mir("shared-lease.doria", source)
            .unwrap_or_else(|diagnostics| panic!("{between}: {diagnostics:#?}"));
        doriac::mir_validation::validate_program(&program)
            .unwrap_or_else(|error| panic!("{between}: {}", error.message));

        let views = take_views_of_store(&mut program, property);
        let main = program
            .functions
            .iter_mut()
            .find(|function| function.name == "main")
            .unwrap();
        // Directly after the first store, before the lease or label changes.
        let (block, first) = main
            .blocks
            .iter()
            .enumerate()
            .find_map(|(block, contents)| {
                contents
                    .statements
                    .iter()
                    .position(|statement| matches!(statement, Statement::AssignProperty { .. }))
                    .map(|index| (block, index))
            })
            .unwrap();
        main.blocks[block]
            .statements
            .splice(first + 1..first + 1, views);
        let error = doriac::mir_validation::validate_program(&program)
            .expect_err("a view must not outlive the object it was formed over");
        assert!(
            error
                .message
                .contains("source access conflicts with a live borrowed view"),
            "{between}: {}",
            error.message
        );
    }
}

#[test]
fn shared_validator_rejects_writable_operations_over_the_readonly_family() {
    let source = r#"
class Value {}

function main(): void
{
    let $shared = new WritableSharedReference(new Value());
    let $second = $shared->share();
}
"#;
    let mut program = doriac::lower_source_to_mir("malformed-writable-family.doria", source)
        .expect("valid writable sharing should lower");
    let main = program
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    let strong = main
        .locals
        .iter()
        .find(|local| local.name == "shared")
        .expect("strong local should exist")
        .id;
    let class = match main.locals[strong.0].ty {
        Type::WritableSharedReference(doriac::mir::SharedPayload::Class(class)) => class,
        other => panic!("expected writable class handle, got {other}"),
    };
    main.locals[strong.0].ty = Type::SharedReference(doriac::mir::SharedPayload::Class(class));

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("writable retain must reject a readonly-family local");
    assert!(error.message.contains("mismatched shared-handle rvalue"));
}

#[test]
fn shared_validator_rejects_nullable_access_family_mismatches() {
    let mut program =
        doriac::lower_source_to_mir("nullable-access-family.doria", nullable_access_source())
            .expect("valid nullable access should lower");
    let main = program
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    let access = main
        .locals
        .iter_mut()
        .find(|local| local.name == "access")
        .expect("access local should exist");
    let Type::NullableReadonlySharedReferenceAccess(payload) = access.ty else {
        panic!("expected nullable readonly access, got {}", access.ty);
    };
    access.ty = Type::NullableWritableSharedReferenceAccess(payload);

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("nullable access families must match exactly");
    assert!(error.message.contains("mismatched shared-handle rvalue"));
}

#[test]
fn shared_validator_requires_presence_proof_for_nullable_access_unwraps() {
    let mut program =
        doriac::lower_source_to_mir("nullable-access-proof.doria", nullable_access_source())
            .expect("valid nullable access should lower");
    let main = program
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .expect("main should exist");
    let branch =
        main.blocks
            .iter_mut()
            .find(|block| {
                matches!(
                    block.terminator,
                    Terminator::Branch {
                        condition:
                            doriac::mir::BoolExpression::NullableSharedReferenceAccessIsPresent(_),
                        ..
                    }
                )
            })
            .expect("nullable access presence branch should exist");
    let Terminator::Branch { condition, .. } = &mut branch.terminator else {
        unreachable!("branch was selected above");
    };
    *condition = doriac::mir::BoolExpression::Use {
        operand: Operand::Scalar(ScalarValue::Bool(true)),
    };

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("nullable access unwraps require a dominating presence proof");
    assert!(error
        .message
        .contains("without a dominating presence proof"));
}

#[test]
fn shared_validator_rejects_noncanonical_bytes_storage() {
    let mut program = valid_void_program();
    program.collection_types.push(CollectionType {
        id: CollectionTypeId(0),
        kind: CollectionKind::Bytes,
        key: None,
        value: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
        comparator: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("Bytes must always use the packed uint8 element contract");
    assert!(error.message.contains("Bytes collection"));
    assert!(error.message.contains("packed uint8"));
}

#[test]
fn shared_validator_enforces_stage26_collection_capabilities() {
    for (name, collection, expected) in [
        (
            "missing sorted comparator",
            CollectionType {
                id: CollectionTypeId(0),
                kind: CollectionKind::SortedSet,
                key: None,
                value: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
                comparator: None,
            },
            "comparator identity",
        ),
        (
            "float sorted comparator",
            CollectionType {
                id: CollectionTypeId(0),
                kind: CollectionKind::PriorityQueue,
                key: None,
                value: Type::Scalar(ScalarType::Float(FloatType::Float64)),
                comparator: Some(CollectionComparator::SignedInteger(64)),
            },
            "comparator identity",
        ),
        (
            "deque comparator",
            CollectionType {
                id: CollectionTypeId(0),
                kind: CollectionKind::Deque,
                key: None,
                value: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
                comparator: Some(CollectionComparator::SignedInteger(64)),
            },
            "must not carry a comparator",
        ),
    ] {
        let mut program = valid_void_program();
        program.collection_types.push(collection);
        let error = doriac::mir_validation::validate_program(&program)
            .expect_err(&format!("{name} must be rejected"));
        assert!(
            error.message.contains(expected),
            "{name}: {}",
            error.message
        );
    }
}

fn nullable_access_source() -> &'static str {
    r#"
class Value
{
    int $number = 1;
}

function main(): void throws Doria\Std\Io\IoError
{
    ?WritableSharedReference<Value> $source = null;
    ?ReadonlySharedReferenceAccess<Value> $access =
        $source?->acquireReadonlyAccess();
    if ($access != null) {
        echo "{$access->number}";
    }
}
"#
}

#[test]
fn shared_validator_enforces_sequence_fill_shape() {
    let mut program = valid_void_program();
    program.collection_types.push(CollectionType {
        id: CollectionTypeId(0),
        kind: CollectionKind::List,
        key: None,
        value: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
        comparator: None,
    });
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "values".to_string(),
        ty: Type::Collection(CollectionTypeId(0)),
        writable: false,
        owned: true,
        synthetic: false,
        binding: None,
    });
    program.functions[0].blocks[0].statements = vec![
        Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Collection(CollectionExpression::Fill {
                collection: CollectionTypeId(0),
                value: Box::new(Rvalue::Value(ValueExpression::Integer(
                    IntegerExpression::constant(
                        IntegerValue::from_i128(IntegerType::Int64, 7).expect("valid int"),
                    ),
                ))),
                count: Box::new(IntegerExpression::constant(
                    IntegerValue::from_i128(IntegerType::Int64, 3).expect("valid int"),
                )),
                count_span: doriac::source::Span::default(),
            }),
        },
        Statement::DropCollection {
            local: LocalId(0),
            collection: CollectionTypeId(0),
        },
    ];
    doriac::mir_validation::validate_program(&program)
        .expect("well-typed sequence fill MIR should validate");

    let mut keyed = program.clone();
    keyed.collection_types[0].kind = CollectionKind::Dictionary;
    keyed.collection_types[0].key = Some(Type::String);
    let error = doriac::mir_validation::validate_program(&keyed)
        .expect_err("fill MIR must reject keyed destinations");
    assert!(error
        .message
        .contains("collection fill destination is not a sequence"));

    let mut narrow_count = program;
    let Statement::AssignLocal {
        value: Rvalue::Collection(CollectionExpression::Fill { count, .. }),
        ..
    } = &mut narrow_count.functions[0].blocks[0].statements[0]
    else {
        panic!("expected fill assignment");
    };
    **count = IntegerExpression::constant(
        IntegerValue::from_i128(IntegerType::Int32, 3).expect("valid int32"),
    );
    let error = doriac::mir_validation::validate_program(&narrow_count)
        .expect_err("fill MIR must reject non-int counts");
    assert!(error.message.contains("collection fill count is not int"));
}

#[test]
fn shared_validator_requires_exact_is_proof_for_mixed_payload_reads() {
    let mut program = valid_void_program();
    program.functions[0].return_type =
        ReturnType::Value(Type::Scalar(ScalarType::Integer(IntegerType::Int64)));
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "value".to_string(),
        ty: Type::Mixed,
        writable: false,
        owned: true,
        synthetic: false,
        binding: None,
    });
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Mixed(doriac::mir::MixedExpression::BoxValue {
                value: ValueExpression::Integer(doriac::mir::IntegerExpression::Use {
                    ty: IntegerType::Int64,
                    operand: Operand::Scalar(ScalarValue::Integer(IntegerValue::from_bits(
                        IntegerType::Int64,
                        1,
                    ))),
                }),
                tag: doriac::mir::MixedTag::Integer(IntegerType::Int64),
            }),
        });
    program.functions[0].blocks[0].terminator = Terminator::Return(Rvalue::Value(
        ValueExpression::Integer(doriac::mir::IntegerExpression::Use {
            ty: IntegerType::Int64,
            operand: Operand::MixedPayload {
                mixed: LocalId(0),
                tag: doriac::mir::MixedTag::Integer(IntegerType::Int64),
            },
        }),
    ));

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("mixed payload reads require a dominating exact is proof");
    assert!(error
        .message
        .contains("without a dominating exact `is` proof"));
}

#[test]
fn shared_validator_limits_explicit_string_drops_to_synthetic_temporaries() {
    let mut program = valid_void_program();
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "_string0".to_string(),
        ty: Type::String,
        writable: false,
        synthetic: true,
        binding: None,
        owned: false,
    });
    program.functions[0].blocks[0].statements = vec![
        Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::String(StringExpression::Literal("path".to_string())),
        },
        Statement::DropString { local: LocalId(0) },
    ];
    doriac::mir_validation::validate_program(&program)
        .expect("a synthetic string temporary may be released explicitly");

    program.functions[0].locals[0].synthetic = false;
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an ordinary Doria string local must not be explicitly dropped");
    assert!(error
        .message
        .contains("string drop must reference a synthetic string local"));
}

#[test]
fn shared_validator_rejects_string_main_return() {
    let mut program = valid_void_program();
    program.functions[0].return_type = ReturnType::Value(Type::String);
    program.functions[0].blocks[0].terminator =
        Terminator::Return(Rvalue::String(StringExpression::Literal("bad".to_string())));

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("main returning string must be rejected");
    assert!(error
        .message
        .contains("entry function must return void or int/int64"));
}

#[test]
fn shared_validator_rejects_owned_nullable_class_statics() {
    let mut program = class_program();
    program.statics.push(StaticProperty {
        id: StaticId(0),
        class: ClassId(0),
        name: "cached".to_string(),
        source_span: Default::default(),
        ty: Type::NullableClass(ClassId(1)),
        writable: false,
        initializer: StaticValue::Null,
        access: doriac::ast::MemberAccess::External,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("owned nullable statics must wait for static lifetime support");
    assert!(error
        .message
        .contains("owned class type before owned static lifetime support"));
}

#[test]
fn shared_validator_requires_control_flow_proof_for_nullable_class_unwraps() {
    let mut invalid = class_program();
    invalid.functions[0].locals = vec![
        nullable_class_local(0, ClassId(0)),
        class_local(1, ClassId(0)),
    ];
    invalid.functions[0].blocks[0].statements = vec![
        Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::NullableClass(NullableClassExpression::Null(ClassId(0))),
        },
        Statement::AssignLocal {
            target: LocalId(1),
            value: Rvalue::Class(ClassExpression::NullableLocalAssumeNonNull {
                class: ClassId(0),
                local: LocalId(0),
                transfer: true,
            }),
        },
    ];

    let error = doriac::mir_validation::validate_program(&invalid)
        .expect_err("an unchecked nullable class unwrap must be rejected");
    assert!(error
        .message
        .contains("without a dominating presence proof"));

    let mut valid = class_program();
    valid.functions[0].locals = vec![
        nullable_class_local(0, ClassId(0)),
        class_local(1, ClassId(0)),
    ];
    valid.functions[0].blocks = vec![
        BasicBlock {
            id: BlockId(0),
            statements: vec![Statement::AssignLocal {
                target: LocalId(0),
                value: Rvalue::NullableClass(NullableClassExpression::Null(ClassId(0))),
            }],
            terminator: Terminator::Branch {
                condition: doriac::mir::BoolExpression::NullableClassIsPresent(Box::new(
                    NullableClassExpression::Local {
                        class: ClassId(0),
                        local: LocalId(0),
                        transfer: false,
                    },
                )),
                then_block: BlockId(1),
                else_block: BlockId(2),
            },
        },
        BasicBlock {
            id: BlockId(1),
            statements: vec![Statement::AssignLocal {
                target: LocalId(1),
                value: Rvalue::Class(ClassExpression::NullableLocalAssumeNonNull {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
            }],
            terminator: Terminator::ReturnVoid,
        },
        BasicBlock {
            id: BlockId(2),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        },
    ];

    valid.functions[0].structure = conditional_plan(0, 1, 2, None);
    doriac::mir_validation::validate_program(&valid)
        .expect("a dominating presence branch must authorize the unwrap");
}

#[test]
fn shared_validator_rejects_scalar_string_assignment_mixing() {
    let mut program = valid_void_program();
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "value".to_string(),
        ty: Type::String,
        writable: true,
        synthetic: false,
        binding: None,
        owned: false,
    });
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Value(ValueExpression::Integer(
                doriac::mir::IntegerExpression::constant(IntegerValue::from_bits(
                    IntegerType::Int64,
                    1,
                )),
            )),
        });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("scalar assigned to string local must be rejected");
    assert!(error.message.contains("string local local0 receives"));
    assert!(error.message.contains("rvalue"));
}

#[test]
fn shared_validator_rejects_nullable_string_main_return() {
    let mut program = valid_void_program();
    program.functions[0].return_type = ReturnType::Value(Type::NullableString);
    program.functions[0].blocks[0].terminator =
        Terminator::Return(Rvalue::NullableString(NullableStringExpression::Null));
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("main returning nullable string must be rejected");
    assert!(error
        .message
        .contains("entry function must return void or int/int64"));
}

#[test]
fn shared_validator_rejects_nullable_rvalue_assigned_to_plain_string() {
    let mut program = valid_void_program();
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "value".to_string(),
        ty: Type::String,
        writable: true,
        synthetic: false,
        binding: None,
        owned: false,
    });
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::NullableString(NullableStringExpression::Null),
        });
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("nullable rvalue must not enter a plain string local");
    assert!(error.message.contains("string local"));
    assert!(error.message.contains("nullable-string rvalue"));
}

#[test]
fn shared_validator_rejects_invalid_format_index_and_argument_type() {
    for format in [
        FormatExpression {
            pieces: vec![FormatPiece::Argument {
                index: 1,
                spec: decimal_spec(),
            }],
            arguments: vec![],
        },
        FormatExpression {
            pieces: vec![FormatPiece::Argument {
                index: 0,
                spec: decimal_spec(),
            }],
            arguments: vec![FormatArgument::String(StringExpression::Literal(
                "wrong".to_string(),
            ))],
        },
    ] {
        let mut program = valid_void_program();
        program.functions[0].blocks[0]
            .statements
            .push(Statement::Printf(format));
        doriac::mir_validation::validate_program(&program)
            .expect_err("invalid checked format MIR must be rejected");
    }
}

#[test]
fn shared_validator_preserves_implicit_display_borrows_across_format_arguments() {
    let mut program = class_program();
    let label = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: label,
        name: "label".to_string(),
        ty: Type::String,
        writable: false,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(ClassId(0), [(label, FieldType::String)], 8);
    let mut receiver = class_local(0, ClassId(0));
    receiver.writable = true;
    program.functions[0].locals.push(receiver);
    let receiver_argument = || {
        Rvalue::Class(ClassExpression::Local {
            class: ClassId(0),
            local: LocalId(0),
            transfer: false,
        })
    };
    let display_call = StringExpression::Call {
        span: Default::default(),
        function: FunctionId(1),
        args: vec![receiver_argument()],
    };
    let update_call = StringExpression::Call {
        span: Default::default(),
        function: FunctionId(2),
        args: vec![receiver_argument()],
    };
    program.functions[0].blocks[0]
        .statements
        .push(Statement::Printf(FormatExpression {
            pieces: vec![
                FormatPiece::Argument {
                    index: 0,
                    spec: display_spec(),
                },
                FormatPiece::Argument {
                    index: 1,
                    spec: display_spec(),
                },
            ],
            arguments: vec![
                FormatArgument::ClassDisplay(display_call.clone()),
                FormatArgument::String(update_call),
            ],
        }));
    for (id, name, writable) in [
        (FunctionId(1), "display", false),
        (FunctionId(2), "update", true),
    ] {
        let mut parameter = borrowed_class_local(0, ClassId(0));
        parameter.writable = writable;
        program.functions.push(Function {
            id,
            name: name.to_string(),
            source_span: Default::default(),
            method: None,
            diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
            type_arguments: Vec::new(),
            virtual_slot: None,
            receiver_mode: None,
            params: vec![LocalId(0)],
            parameter_modes: vec![FunctionParameterMode::Readonly],
            return_type: ReturnType::Value(Type::String),
            return_borrow: None,
            required_checked_effects: Vec::new(),
            ambient_checked_effects: Vec::new(),
            test_assertion_checked_effects: Vec::new(),
            checked_effects: Vec::new(),
            locals: vec![parameter],
            blocks: vec![BasicBlock {
                id: BlockId(0),
                statements: vec![],
                terminator: Terminator::Return(Rvalue::String(StringExpression::Literal(
                    name.to_string(),
                ))),
            }],
            entry_block: BlockId(0),
            unsafe_regions: Vec::new(),
            structure: doriac::mir::StructurePlan::default(),
            closure: None,
        });
    }

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("class display must remain borrowed through later format arguments");
    assert!(error
        .message
        .contains("takes overlapping writable borrows of class local local0"));

    program.functions[2].locals[0].writable = false;
    doriac::mir_validation::validate_program(&program)
        .expect("multiple readonly format borrows do not conflict");

    program.functions[2].locals[0].writable = true;
    let Statement::Printf(format) = &mut program.functions[0].blocks[0].statements[0] else {
        unreachable!()
    };
    format.arguments[0] = FormatArgument::String(display_call);
    doriac::mir_validation::validate_program(&program).expect(
        "an explicit string-producing call ends its receiver borrow before the next argument",
    );

    let Statement::Printf(format) = &mut program.functions[0].blocks[0].statements[0] else {
        unreachable!()
    };
    format.arguments[0] = FormatArgument::ClassDisplay(StringExpression::Call {
        span: Default::default(),
        function: FunctionId(1),
        args: vec![Rvalue::Class(ClassExpression::New {
            span: Default::default(),
            class: ClassId(0),
            concrete_class: ClassId(0),
            properties: vec![PropertyValue {
                property: label,
                source: PropertyValueSource::Expression(Rvalue::String(StringExpression::Literal(
                    "temporary".to_string(),
                ))),
            }],
            constructor: None,
            args: vec![],
        })],
    });
    doriac::mir_validation::validate_program(&program)
        .expect("displaying an owned temporary does not borrow the later argument's owner");

    let Statement::Printf(format) = &mut program.functions[0].blocks[0].statements[0] else {
        unreachable!()
    };
    format.arguments[0] = FormatArgument::String(StringExpression::Property {
        object: LocalId(0),
        property: label,
    });
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a format property read must remain live through later arguments");
    assert!(error
        .message
        .contains("takes overlapping writable borrows of class local local0"));

    let Statement::Printf(format) = &mut program.functions[0].blocks[0].statements[0] else {
        unreachable!()
    };
    format.pieces.swap(0, 1);
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("noncanonical format evaluation order must be rejected");
    assert!(error.message.contains("canonical evaluation order"));
}

#[test]
fn shared_validator_requires_class_calls_to_return_the_declared_class() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::Call {
                class: ClassId(0),
                function: FunctionId(1),
                args: vec![],
                return_borrow: None,
                span: Default::default(),
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "makeOther".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![],
        parameter_modes: vec![],
        return_type: ReturnType::Value(Type::Class(ClassId(1))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(1))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::Class(ClassExpression::Local {
                class: ClassId(1),
                local: LocalId(0),
                transfer: true,
            })),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("class calls cannot lie about their return class");
    assert!(error
        .message
        .contains("class#0 call targets a function returning unrelated class#1"));
}

#[test]
fn shared_validator_skips_the_implicit_constructor_receiver() {
    let mut program = class_program();
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::String(StringExpression::Literal(
                    "value".to_string(),
                ))],
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Message::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed_class_local(0, ClassId(0)),
            Local {
                id: LocalId(1),
                name: "text".to_string(),
                ty: Type::String,
                writable: false,
                synthetic: false,
                binding: None,
                owned: false,
            },
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    doriac::mir_validation::validate_program(&program)
        .expect("source constructor arguments exclude the synthetic receiver");
}

#[test]
fn shared_validator_requires_promoted_class_arguments_to_transfer_ownership() {
    let mut program = class_program();
    let child = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties = vec![Property {
        id: child,
        name: "child".to_string(),
        ty: Type::Class(ClassId(1)),
        writable: false,
        promoted: true,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    }];
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(child, FieldType::Class(ClassId(1)))],
        std::mem::size_of::<usize>() as u32,
    );
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![PropertyValue {
                    property: child,
                    source: PropertyValueSource::ConstructorArgument(0),
                }],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::Class(ClassExpression::Local {
                    class: ClassId(1),
                    local: LocalId(1),
                    transfer: false,
                })],
            }),
        });
    let mut borrowed_child = class_local(1, ClassId(1));
    borrowed_child.owned = false;
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Parent::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![borrowed_class_local(0, ClassId(0)), borrowed_child],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a promoted class property must receive ownership");
    assert!(error
        .message
        .contains("argument 1 receives borrowed class local local1"));
}

#[test]
fn shared_validator_rejects_borrowing_and_transferring_one_class_local_in_a_call() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(1),
            args: vec![
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: false,
                }),
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
            ],
        });
    let mut borrowed = class_local(0, ClassId(0));
    borrowed.owned = false;
    program.functions.push(Function {
        id: FunctionId(1),
        name: "borrowAndTake".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![borrowed, class_local(1, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a class local cannot be borrowed and transferred by one call");
    assert!(error
        .message
        .contains("both borrows and transfers class local local0"));
}

#[test]
fn shared_validator_enforces_writable_class_argument_rules() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(1),
            args: vec![Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(0),
                transfer: false,
            })],
        });
    let mut parameter = borrowed_class_local(0, ClassId(0));
    parameter.writable = true;
    program.functions.push(Function {
        id: FunctionId(1),
        name: "mutate".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![parameter],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("readonly class arguments cannot satisfy writable parameters");
    assert!(error.message.contains("requires a writable class value"));

    program.functions[0].locals[0].writable = true;
    doriac::mir_validation::validate_program(&program)
        .expect("a writable class argument should satisfy a writable parameter");

    let Statement::CallVoid { args, .. } = &mut program.functions[0].blocks[0].statements[0] else {
        unreachable!("the fixture contains a call")
    };
    args.push(Rvalue::Class(ClassExpression::Local {
        class: ClassId(0),
        local: LocalId(0),
        transfer: false,
    }));
    program.functions[1].params.push(LocalId(1));
    program.functions[1]
        .parameter_modes
        .push(FunctionParameterMode::Readonly);
    program.functions[1]
        .locals
        .push(borrowed_class_local(1, ClassId(0)));
    for (left_writable, right_writable) in [(true, true), (true, false), (false, true)] {
        program.functions[1].locals[0].writable = left_writable;
        program.functions[1].locals[1].writable = right_writable;
        let error = doriac::mir_validation::validate_program(&program)
            .expect_err("a writable borrow cannot overlap another borrow in one call");
        assert!(error
            .message
            .contains("takes overlapping writable borrows of class local local0"));
    }

    program.functions[1].locals[0].writable = false;
    program.functions[1].locals[1].writable = false;
    doriac::mir_validation::validate_program(&program)
        .expect("multiple readonly borrows of one class local should remain valid");
}

#[test]
fn shared_validator_does_not_keep_nested_argument_borrows_alive() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(2),
            args: vec![
                Rvalue::String(StringExpression::Call {
                    span: Default::default(),
                    function: FunctionId(1),
                    args: vec![Rvalue::Class(ClassExpression::Local {
                        class: ClassId(0),
                        local: LocalId(0),
                        transfer: false,
                    })],
                }),
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
            ],
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "label".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::String),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![borrowed_class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::String(StringExpression::Literal(
                "box".to_string(),
            ))),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    program.functions.push(Function {
        id: FunctionId(2),
        name: "sink".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            Local {
                id: LocalId(0),
                name: "label".to_string(),
                ty: Type::String,
                writable: false,
                owned: false,
                synthetic: false,
                binding: None,
            },
            class_local(1, ClassId(0)),
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    doriac::mir_validation::validate_program(&program)
        .expect("a nested borrow should end before the next outer argument");
}

#[test]
fn shared_validator_preserves_constant_boolean_move_reachability() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks = vec![
        BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Branch {
                condition: doriac::mir::BoolExpression::Binary {
                    op: doriac::mir::BoolBinaryOp::And,
                    left: Box::new(doriac::mir::BoolExpression::Use {
                        operand: Operand::Scalar(ScalarValue::Bool(false)),
                    }),
                    right: Box::new(doriac::mir::BoolExpression::Call {
                        span: Default::default(),
                        function: FunctionId(1),
                        args: vec![Rvalue::Class(ClassExpression::Local {
                            class: ClassId(0),
                            local: LocalId(0),
                            transfer: true,
                        })],
                    }),
                },
                then_block: BlockId(1),
                else_block: BlockId(2),
            },
        },
        BasicBlock {
            id: BlockId(1),
            statements: vec![Statement::CallVoid {
                span: Default::default(),
                function: FunctionId(2),
                args: vec![Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                })],
            }],
            terminator: Terminator::Jump(BlockId(3)),
        },
        BasicBlock {
            id: BlockId(2),
            statements: vec![],
            terminator: Terminator::Jump(BlockId(3)),
        },
        BasicBlock {
            id: BlockId(3),
            statements: vec![Statement::CallVoid {
                span: Default::default(),
                function: FunctionId(3),
                args: vec![Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: false,
                })],
            }],
            terminator: Terminator::ReturnVoid,
        },
    ];
    program.functions[0].structure = conditional_plan(0, 1, 2, Some(3));
    program.functions.push(Function {
        id: FunctionId(1),
        name: "probe".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::Scalar(ScalarType::Bool)),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::Value(ValueExpression::Bool(
                doriac::mir::BoolExpression::Use {
                    operand: Operand::Scalar(ScalarValue::Bool(true)),
                },
            ))),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    program.functions.push(Function {
        id: FunctionId(2),
        name: "consume".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    program.functions.push(Function {
        id: FunctionId(3),
        name: "inspect".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![borrowed_class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    doriac::mir_validation::validate_program(&program)
        .expect("short-circuited and unreachable transfers must not move the class local");
}

#[test]
fn shared_validator_tracks_nested_transfers_across_outer_call_arguments() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(1),
            args: vec![
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: false,
                }),
                Rvalue::String(StringExpression::Call {
                    span: Default::default(),
                    function: FunctionId(2),
                    args: vec![Rvalue::Class(ClassExpression::Local {
                        class: ClassId(0),
                        local: LocalId(0),
                        transfer: true,
                    })],
                }),
            ],
        });

    let mut borrowed = class_local(0, ClassId(0));
    borrowed.owned = false;
    program.functions.push(Function {
        id: FunctionId(1),
        name: "inspectWithLabel".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed,
            Local {
                id: LocalId(1),
                name: "label".to_string(),
                ty: Type::String,
                writable: false,
                synthetic: false,
                binding: None,
                owned: false,
            },
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    program.functions.push(Function {
        id: FunctionId(2),
        name: "consumeAndLabel".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::String),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Unreachable,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("nested transfers must conflict with persistent outer-call borrows");
    assert!(error
        .message
        .contains("both borrows and transfers class local local0"));
}

#[test]
fn shared_validator_tracks_property_borrows_across_outer_call_arguments() {
    let mut program = class_program();
    let label = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: label,
        name: "label".to_string(),
        ty: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
        writable: false,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(label, FieldType::Integer(IntegerType::Int64))],
        8,
    );
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(1),
            args: vec![
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
                Rvalue::Value(ValueExpression::Integer(
                    doriac::mir::IntegerExpression::Use {
                        ty: IntegerType::Int64,
                        operand: Operand::Property {
                            object: LocalId(0),
                            property: label,
                        },
                    },
                )),
            ],
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "takeWithLabel".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            class_local(0, ClassId(0)),
            Local {
                id: LocalId(1),
                name: "label".to_string(),
                ty: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
                writable: false,
                synthetic: false,
                binding: None,
                owned: false,
            },
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a call cannot read a property after transferring its object");
    assert!(error
        .message
        .contains("both borrows and transfers class local local0"));

    program.functions[0].locals[0].writable = true;
    let Statement::CallVoid { args, .. } = &mut program.functions[0].blocks[0].statements[0] else {
        unreachable!("the fixture contains a call")
    };
    args.reverse();
    let Rvalue::Class(ClassExpression::Local { transfer, .. }) = &mut args[1] else {
        unreachable!("the fixture's second argument is the class local")
    };
    *transfer = false;
    program.functions[1].locals = vec![
        Local {
            id: LocalId(0),
            name: "label".to_string(),
            ty: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
            writable: false,
            synthetic: false,
            binding: None,
            owned: false,
        },
        borrowed_class_local(1, ClassId(0)),
    ];
    program.functions[1].locals[1].writable = true;

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a property read cannot overlap a later writable borrow");
    assert!(error
        .message
        .contains("takes overlapping writable borrows of class local local0"));

    program.functions[1].locals[1].writable = false;
    doriac::mir_validation::validate_program(&program)
        .expect("a property read may overlap a later readonly borrow");

    let property_read = doriac::mir::IntegerExpression::Use {
        ty: IntegerType::Int64,
        operand: Operand::Property {
            object: LocalId(0),
            property: label,
        },
    };
    let writable_call = doriac::mir::IntegerExpression::Call {
        span: Default::default(),
        ty: IntegerType::Int64,
        function: FunctionId(2),
        args: vec![Rvalue::Class(ClassExpression::Local {
            class: ClassId(0),
            local: LocalId(0),
            transfer: false,
        })],
    };
    program.functions[0].blocks[0].statements[0] = Statement::CallVoid {
        span: Default::default(),
        function: FunctionId(1),
        args: vec![Rvalue::Value(ValueExpression::Integer(
            doriac::mir::IntegerExpression::Binary {
                span: Default::default(),
                right_span: Default::default(),
                ty: IntegerType::Int64,
                op: doriac::mir::IntegerBinaryOp::Add,
                left: Box::new(property_read),
                right: Box::new(writable_call),
            },
        ))],
    };
    program.functions[1].params = vec![LocalId(0)];
    program.functions[1].locals.truncate(1);
    let mut writable = borrowed_class_local(0, ClassId(0));
    writable.writable = true;
    program.functions.push(Function {
        id: FunctionId(2),
        name: "update".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::Scalar(ScalarType::Integer(IntegerType::Int64))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![writable],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::Value(ValueExpression::Integer(
                doriac::mir::IntegerExpression::constant(IntegerValue::from_bits(
                    IntegerType::Int64,
                    1,
                )),
            ))),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a nested writable call cannot overlap an earlier property read");
    assert!(error
        .message
        .contains("takes overlapping writable borrows of class local local0"));
}

#[test]
fn shared_validator_rejects_invalid_class_new_property_sources() {
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    for value in [
        PropertyValue {
            property: PropertyId {
                class: ClassId(1),
                index: 0,
            },
            source: PropertyValueSource::ConstructorArgument(0),
        },
        PropertyValue {
            property,
            source: PropertyValueSource::Expression(Rvalue::Value(ValueExpression::Integer(
                doriac::mir::IntegerExpression::constant(IntegerValue::from_bits(
                    IntegerType::Int64,
                    1,
                )),
            ))),
        },
        PropertyValue {
            property,
            source: PropertyValueSource::ConstructorArgument(99),
        },
    ] {
        let mut program = class_new_program();
        let Statement::AssignLocal {
            value: Rvalue::Class(ClassExpression::New { properties, .. }),
            ..
        } = &mut program.functions[0].blocks[0].statements[0]
        else {
            panic!("class new fixture");
        };
        properties.push(value);
        doriac::mir_validation::validate_program(&program)
            .expect_err("invalid class property initialization must be rejected");
    }

    let mut valid = class_new_program();
    let Statement::AssignLocal {
        value: Rvalue::Class(ClassExpression::New { properties, .. }),
        ..
    } = &mut valid.functions[0].blocks[0].statements[0]
    else {
        panic!("class new fixture");
    };
    properties.push(PropertyValue {
        property,
        source: PropertyValueSource::ConstructorArgument(0),
    });
    doriac::mir_validation::validate_program(&valid)
        .expect("matching constructor property source should validate");
}

#[test]
fn shared_validator_rejects_reusing_a_moved_constructor_argument() {
    let mut program = class_program();
    let first = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    let second = PropertyId {
        class: ClassId(0),
        index: 1,
    };
    program.classes[0].properties = vec![
        Property {
            id: first,
            name: "first".to_string(),
            ty: Type::Class(ClassId(1)),
            writable: false,
            promoted: true,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
        Property {
            id: second,
            name: "second".to_string(),
            ty: Type::Class(ClassId(1)),
            writable: false,
            promoted: true,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
    ];
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [
            (first, FieldType::Class(ClassId(1))),
            (second, FieldType::Class(ClassId(1))),
        ],
        std::mem::size_of::<usize>() as u32,
    );
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![
                    PropertyValue {
                        property: first,
                        source: PropertyValueSource::ConstructorArgument(0),
                    },
                    PropertyValue {
                        property: second,
                        source: PropertyValueSource::ConstructorArgument(0),
                    },
                ],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::Class(ClassExpression::Local {
                    class: ClassId(1),
                    local: LocalId(1),
                    transfer: true,
                })],
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Pair::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed_class_local(0, ClassId(0)),
            class_local(1, ClassId(1)),
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("one class owner cannot initialize multiple properties");
    assert!(error
        .message
        .contains("gives constructor argument 0 to more than one property"));
}

#[test]
fn shared_validator_rejects_reusing_a_class_local_for_properties() {
    let mut program = class_program();
    let first = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    let second = PropertyId {
        class: ClassId(0),
        index: 1,
    };
    program.classes[0].properties = vec![
        Property {
            id: first,
            name: "first".to_string(),
            ty: Type::Class(ClassId(1)),
            writable: false,
            promoted: false,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
        Property {
            id: second,
            name: "second".to_string(),
            ty: Type::Class(ClassId(1)),
            writable: false,
            promoted: false,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
    ];
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [
            (first, FieldType::Class(ClassId(1))),
            (second, FieldType::Class(ClassId(1))),
        ],
        std::mem::size_of::<usize>() as u32,
    );
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![
                    PropertyValue {
                        property: first,
                        source: PropertyValueSource::Expression(Rvalue::Class(
                            ClassExpression::Local {
                                class: ClassId(1),
                                local: LocalId(1),
                                transfer: true,
                            },
                        )),
                    },
                    PropertyValue {
                        property: second,
                        source: PropertyValueSource::Expression(Rvalue::Class(
                            ClassExpression::Local {
                                class: ClassId(1),
                                local: LocalId(1),
                                transfer: true,
                            },
                        )),
                    },
                ],
                constructor: None,
                args: vec![],
            }),
        });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("one class local cannot initialize multiple properties");
    assert!(error
        .message
        .contains("transfers class local local1 more than once"));
}

#[test]
fn shared_validator_tracks_nested_transfers_across_property_initializers() {
    let mut program = class_program();
    let first = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    let second = PropertyId {
        class: ClassId(0),
        index: 1,
    };
    program.classes[0].properties = vec![
        Property {
            id: first,
            name: "first".to_string(),
            ty: Type::Class(ClassId(1)),
            writable: false,
            promoted: false,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
        Property {
            id: second,
            name: "second".to_string(),
            ty: Type::Class(ClassId(1)),
            writable: false,
            promoted: false,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
    ];
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [
            (first, FieldType::Class(ClassId(1))),
            (second, FieldType::Class(ClassId(1))),
        ],
        8,
    );
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: [first, second]
                    .into_iter()
                    .map(|property| PropertyValue {
                        property,
                        source: PropertyValueSource::Expression(Rvalue::Class(
                            ClassExpression::Call {
                                class: ClassId(1),
                                function: FunctionId(1),
                                args: vec![Rvalue::Class(ClassExpression::Local {
                                    class: ClassId(1),
                                    local: LocalId(1),
                                    transfer: true,
                                })],
                                return_borrow: None,
                                span: Default::default(),
                            },
                        )),
                    })
                    .collect(),
                constructor: None,
                args: vec![],
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "relay".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::Class(ClassId(1))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(1))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::Class(ClassExpression::Local {
                class: ClassId(1),
                local: LocalId(0),
                transfer: true,
            })),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("nested property initializers cannot transfer one owner twice");
    assert!(error
        .message
        .contains("transfers class local local1 more than once"));
}

#[test]
fn shared_validator_rejects_a_promoted_class_owner_also_owned_by_the_constructor_parameter() {
    let mut program = class_program();
    let child = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties = vec![Property {
        id: child,
        name: "child".to_string(),
        ty: Type::Class(ClassId(1)),
        writable: false,
        promoted: true,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    }];
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(child, FieldType::Class(ClassId(1)))],
        std::mem::size_of::<usize>() as u32,
    );
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![PropertyValue {
                    property: child,
                    source: PropertyValueSource::ConstructorArgument(0),
                }],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::Class(ClassExpression::Local {
                    class: ClassId(1),
                    local: LocalId(1),
                    transfer: true,
                })],
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Parent::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed_class_local(0, ClassId(0)),
            class_local(1, ClassId(1)),
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a promoted class owner cannot also be owned by the constructor parameter");
    assert!(error.message.contains(
        "gives constructor argument 0 to a property and an owning constructor parameter"
    ));
}

#[test]
fn shared_validator_invalidates_promoted_class_aliases_after_property_replacement() {
    let (mut program, child) = promoted_class_alias_program();
    program.functions[1].blocks[0].statements = vec![
        Statement::AssignProperty {
            object: LocalId(0),
            property: child,
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(1),
                concrete_class: ClassId(1),
                properties: vec![],
                constructor: None,
                args: vec![],
            }),
            kind: mir::PropertyWriteKind::Replace,
            span: Default::default(),
        },
        Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(2),
            args: vec![Rvalue::Class(ClassExpression::Local {
                class: ClassId(1),
                local: LocalId(1),
                transfer: false,
            })],
        },
    ];

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("replacing a promoted class property must invalidate its parameter alias");
    assert!(error
        .message
        .contains("uses class local local1 after its ownership ended"));
}

#[test]
fn shared_validator_rejects_construction_borrows_after_transfers() {
    let (mut program, _) = promoted_class_alias_program();
    program.classes[0].properties[0].promoted = false;
    let Statement::AssignLocal {
        value: Rvalue::Class(ClassExpression::New {
            properties, args, ..
        }),
        ..
    } = &mut program.functions[0].blocks[0].statements[0]
    else {
        panic!("class new fixture");
    };
    properties[0].source = PropertyValueSource::Expression(Rvalue::Class(ClassExpression::Local {
        class: ClassId(1),
        local: LocalId(1),
        transfer: true,
    }));
    args[0] = Rvalue::Class(ClassExpression::Local {
        class: ClassId(1),
        local: LocalId(1),
        transfer: false,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("construction cannot borrow an owner after an earlier initializer moved it");
    assert!(error
        .message
        .contains("both borrows and transfers class local local1"));
}

#[test]
fn shared_validator_keeps_initializer_borrows_live_through_constructor_arguments() {
    let mut program = class_new_program();
    let target = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    let source = PropertyId {
        class: ClassId(1),
        index: 0,
    };
    program.classes[0].properties[0].promoted = false;
    program.classes[1].properties = vec![Property {
        id: source,
        name: "value".to_string(),
        ty: Type::String,
        writable: false,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    }];
    program.classes[1].layout = compute_class_layout(ClassId(1), [(source, FieldType::String)], 8);
    program.functions[0].locals.push(class_local(1, ClassId(1)));
    let Statement::AssignLocal {
        value: Rvalue::Class(ClassExpression::New {
            properties, args, ..
        }),
        ..
    } = &mut program.functions[0].blocks[0].statements[0]
    else {
        panic!("class new fixture");
    };
    *properties = vec![PropertyValue {
        property: target,
        source: PropertyValueSource::Expression(Rvalue::String(StringExpression::Property {
            object: LocalId(1),
            property: source,
        })),
    }];
    *args = vec![Rvalue::Class(ClassExpression::Local {
        class: ClassId(1),
        local: LocalId(1),
        transfer: true,
    })];
    program.functions[1].locals[1] = class_local(1, ClassId(1));

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an initializer borrow must prevent a later constructor transfer");
    assert!(error
        .message
        .contains("both borrows and transfers class local local1"));

    let Statement::AssignLocal {
        value: Rvalue::Class(ClassExpression::New { args, .. }),
        ..
    } = &mut program.functions[0].blocks[0].statements[0]
    else {
        panic!("class new fixture");
    };
    let Rvalue::Class(ClassExpression::Local { transfer, .. }) = &mut args[0] else {
        panic!("class argument fixture");
    };
    *transfer = false;
    program.functions[0].locals[1].writable = true;
    program.functions[1].locals[1].owned = false;
    program.functions[1].locals[1].writable = true;

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an initializer borrow must prevent a later writable constructor borrow");
    assert!(error
        .message
        .contains("takes overlapping writable borrows of class local local1"));
}

#[test]
fn shared_validator_rejects_class_new_with_missing_properties() {
    let program = class_new_program();
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("class construction must initialize every property");
    assert!(error.message.contains("does not initialize property0"));
}

#[test]
fn shared_validator_requires_class_properties_in_construction_order() {
    let mut program = class_new_program();
    let first = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    let second = PropertyId {
        class: ClassId(0),
        index: 1,
    };
    program.classes[0].properties.push(Property {
        id: second,
        name: "other".to_string(),
        ty: Type::String,
        writable: false,
        promoted: true,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(first, FieldType::String), (second, FieldType::String)],
        std::mem::size_of::<usize>() as u32,
    );
    program.functions[1].params.push(LocalId(2));
    program.functions[1].locals.push(Local {
        id: LocalId(2),
        name: "other".to_string(),
        ty: Type::String,
        writable: false,
        synthetic: false,
        binding: None,
        owned: false,
    });
    let Statement::AssignLocal {
        value: Rvalue::Class(ClassExpression::New {
            properties, args, ..
        }),
        ..
    } = &mut program.functions[0].blocks[0].statements[0]
    else {
        panic!("class new fixture");
    };
    args.push(Rvalue::String(StringExpression::Literal(
        "other".to_string(),
    )));
    properties.extend([
        PropertyValue {
            property: second,
            source: PropertyValueSource::ConstructorArgument(1),
        },
        PropertyValue {
            property: first,
            source: PropertyValueSource::ConstructorArgument(0),
        },
    ]);

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("property initializers must retain canonical construction order");
    assert!(error.message.contains("out of construction order"));
}

#[test]
fn shared_validator_requires_constructor_body_initializers_on_every_return_path() {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "text".to_string(),
        ty: Type::String,
        writable: false,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(property, FieldType::String)],
        std::mem::size_of::<usize>() as u32,
    );
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![PropertyValue {
                    property,
                    source: PropertyValueSource::ConstructorBody,
                }],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::Value(ValueExpression::Bool(
                    doriac::mir::BoolExpression::Use {
                        operand: Operand::Scalar(ScalarValue::Bool(true)),
                    },
                ))],
            }),
        });
    let mut receiver = class_local(0, ClassId(0));
    receiver.owned = false;
    let condition = Local {
        id: LocalId(1),
        name: "condition".to_string(),
        ty: Type::Scalar(ScalarType::Bool),
        writable: false,
        owned: false,
        synthetic: false,
        binding: None,
    };
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Message::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![receiver, condition],
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                statements: vec![],
                terminator: Terminator::Branch {
                    condition: doriac::mir::BoolExpression::Use {
                        operand: Operand::Local(LocalId(1)),
                    },
                    then_block: BlockId(1),
                    else_block: BlockId(2),
                },
            },
            BasicBlock {
                id: BlockId(1),
                statements: vec![Statement::AssignProperty {
                    object: LocalId(0),
                    property,
                    value: Rvalue::String(StringExpression::Literal("ready".to_string())),
                    kind: mir::PropertyWriteKind::Initialize,
                    span: Default::default(),
                }],
                terminator: Terminator::Jump(BlockId(3)),
            },
            BasicBlock {
                id: BlockId(2),
                statements: vec![],
                terminator: Terminator::Jump(BlockId(3)),
            },
            BasicBlock {
                id: BlockId(3),
                statements: vec![],
                terminator: Terminator::ReturnVoid,
            },
        ],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: conditional_plan(0, 1, 2, Some(3)),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("constructor-body initialization must dominate every normal return");
    assert!(error
        .message
        .contains("can return without initializing property0"));

    program.functions[1].blocks[2]
        .statements
        .push(Statement::AssignProperty {
            object: LocalId(0),
            property,
            value: Rvalue::String(StringExpression::Literal("fallback".to_string())),
            kind: mir::PropertyWriteKind::Initialize,
            span: Default::default(),
        });
    doriac::mir_validation::validate_program(&program)
        .expect("mutually exclusive readonly initialization paths are valid");

    let mut duplicate = program.clone();
    duplicate.functions[1].blocks[1]
        .statements
        .push(Statement::AssignProperty {
            object: LocalId(0),
            property,
            value: Rvalue::String(StringExpression::Literal("twice".to_string())),
            kind: mir::PropertyWriteKind::Initialize,
            span: Default::default(),
        });
    let error = doriac::mir_validation::validate_program(&duplicate)
        .expect_err("readonly initialization twice on one path must be rejected");
    assert!(error.message.contains("more than once on one path"));

    let mut read_before_init = program.clone();
    read_before_init.functions[1].blocks[0]
        .statements
        .push(Statement::EchoString(StringExpression::Property {
            object: LocalId(0),
            property,
        }));
    let error = doriac::mir_validation::validate_program(&read_before_init)
        .expect_err("constructor MIR cannot read an uninitialized property");
    assert!(error.message.contains("reads or exposes property0"));

    let mut unreachable_write = program;
    unreachable_write.functions[1].blocks[2].statements.clear();
    unreachable_write.functions[1].blocks[2].terminator = Terminator::Panic {
        message: StringExpression::Literal("stop".to_string()),
        span: Default::default(),
    };
    unreachable_write.functions[1].blocks.push(BasicBlock {
        id: BlockId(4),
        statements: vec![Statement::AssignProperty {
            object: LocalId(0),
            property,
            value: Rvalue::String(StringExpression::Literal("unreachable".to_string())),
            kind: mir::PropertyWriteKind::Initialize,
            span: Default::default(),
        }],
        terminator: Terminator::ReturnVoid,
    });
    doriac::mir_validation::validate_program(&unreachable_write)
        .expect("an unreachable write neither establishes nor invalidates initialization");
}

#[test]
fn shared_validator_enforces_property_write_kinds_independently_of_lowering() {
    let source = r#"
class Token {}

class Holder
{
    writable Token $token;

    function __construct(bool $seeded)
    {
        if ($seeded) {
            $this->token = new Token();
        }
        $this->token = new Token();
    }
}

function main(): void
{
    let $holder = new Holder(true);
}
"#;
    let valid = doriac::lower_source_to_mir("property-write-kinds.doria", source)
        .expect("valid constructor writes should lower");
    doriac::mir_validation::validate_program(&valid)
        .expect("lowering should emit a valid conditional initialization plan");
    let token_property = valid
        .classes
        .iter()
        .find(|class| class.name == "Holder")
        .and_then(|class| {
            class
                .properties
                .iter()
                .find(|property| property.name == "token")
        })
        .map(|property| property.id)
        .expect("Holder::token property metadata");

    let mutate_kind = |program: &mut Program, index: usize, replacement: mir::PropertyWriteKind| {
        let constructor = program
            .functions
            .iter_mut()
            .find(|function| function.name == "Holder::__construct")
            .expect("Holder constructor should exist");
        let statement = constructor
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.statements)
            .filter(|statement| {
                matches!(
                    statement,
                    Statement::AssignProperty { property, .. } if *property == token_property
                )
            })
            .nth(index)
            .expect("constructor property write should exist");
        let Statement::AssignProperty { kind, .. } = statement else {
            unreachable!()
        };
        *kind = replacement;
    };

    let mut replace_before_initialization = valid.clone();
    mutate_kind(
        &mut replace_before_initialization,
        0,
        mir::PropertyWriteKind::Replace,
    );
    assert_malformed(
        &replace_before_initialization,
        &format!(
            "replaces property{} before it is definitely initialized",
            token_property.index
        ),
    );

    let mut initialize_from_maybe_initialized = valid.clone();
    mutate_kind(
        &mut initialize_from_maybe_initialized,
        1,
        mir::PropertyWriteKind::Initialize,
    );
    assert_malformed(
        &initialize_from_maybe_initialized,
        &format!(
            "initializes property{} more than once",
            token_property.index
        ),
    );

    let mut conditional_write_without_merge = valid.clone();
    mutate_kind(
        &mut conditional_write_without_merge,
        0,
        mir::PropertyWriteKind::InitializeOrReplace,
    );
    assert_malformed(
        &conditional_write_without_merge,
        "without a maybe-initialized writable obligation",
    );

    let mut replace_from_maybe_initialized = valid;
    mutate_kind(
        &mut replace_from_maybe_initialized,
        1,
        mir::PropertyWriteKind::Replace,
    );
    assert_malformed(
        &replace_from_maybe_initialized,
        &format!(
            "replaces property{} before it is definitely initialized",
            token_property.index
        ),
    );

    let mut outside_constructor = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    outside_constructor.classes[0].properties.push(Property {
        id: property,
        name: "text".to_string(),
        ty: Type::String,
        writable: true,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    outside_constructor.classes[0].layout =
        compute_class_layout(ClassId(0), [(property, FieldType::String)], 8);
    let mut receiver = class_local(0, ClassId(0));
    receiver.writable = true;
    outside_constructor.functions[0].locals.push(receiver);
    outside_constructor.functions[0].blocks[0]
        .statements
        .push(Statement::AssignProperty {
            object: LocalId(0),
            property,
            value: Rvalue::String(StringExpression::Literal("invalid".to_string())),
            kind: mir::PropertyWriteKind::Initialize,
            span: Default::default(),
        });
    assert_malformed(
        &outside_constructor,
        "initialization does not target the direct constructor receiver",
    );
}

#[test]
fn constructor_property_validation_waits_for_uneven_cfg_joins_to_converge() {
    let source = r#"
class Token {}

class Holder
{
    writable Token $token;

    function __construct(bool $outer, bool $inner)
    {
        if ($outer) {
            if ($inner) {
                $this->token = new Token();
            }
        }
        $this->token = new Token();
    }
}

function main(): void
{
    let $holder = new Holder(true, true);
}
"#;
    let program = doriac::lower_source_to_mir("uneven-constructor-join.doria", source)
        .expect("valid constructor writes should lower");
    doriac::mir_validation::validate_program(&program)
        .expect("strict property-write validation should use converged input states");
}

#[test]
fn shared_validator_rejects_property_assignments_that_transfer_the_receiver() {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "child".to_string(),
        ty: Type::Class(ClassId(0)),
        writable: true,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(property, FieldType::Class(ClassId(0)))],
        std::mem::size_of::<usize>() as u32,
    );
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignProperty {
            object: LocalId(0),
            property,
            value: Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(0),
                transfer: true,
            }),
            kind: mir::PropertyWriteKind::Replace,
            span: Default::default(),
        });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a property assignment cannot consume its receiver before the store");
    assert!(error
        .message
        .contains("assignment to property0 consumes its receiver local0"));
}

#[test]
fn shared_validator_rejects_whole_receiver_uses_but_not_disjoint_fields_in_property_assignment() {
    // Decision 0136: while a property's new value is evaluated, that property
    // is the destination. Disjoint fields and the destination itself may be
    // read; using the receiver as a whole overlaps the destination.
    let mut program = class_program();
    let target = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    let other = PropertyId {
        class: ClassId(0),
        index: 1,
    };
    program.classes[0].properties = vec![
        Property {
            id: target,
            name: "target".to_string(),
            ty: Type::String,
            writable: true,
            promoted: false,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
        Property {
            id: other,
            name: "other".to_string(),
            ty: Type::String,
            writable: false,
            promoted: false,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        },
    ];
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(target, FieldType::String), (other, FieldType::String)],
        8,
    );
    let mut receiver = class_local(0, ClassId(0));
    receiver.writable = true;
    program.functions[0].locals.push(receiver);
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignProperty {
            object: LocalId(0),
            property: target,
            value: Rvalue::String(StringExpression::Property {
                object: LocalId(0),
                property: other,
            }),
            kind: mir::PropertyWriteKind::Replace,
            span: Default::default(),
        });

    doriac::mir_validation::validate_program(&program)
        .expect("a property write may read a disjoint property on its receiver");

    let Statement::AssignProperty { value, .. } = &mut program.functions[0].blocks[0].statements[0]
    else {
        unreachable!("the fixture contains a property assignment")
    };
    *value = Rvalue::String(StringExpression::Property {
        object: LocalId(0),
        property: target,
    });
    doriac::mir_validation::validate_program(&program)
        .expect("an exact-target read remains valid for read-modify-write lowering");

    let mut parameter = borrowed_class_local(0, ClassId(0));
    parameter.writable = true;
    program.functions.push(Function {
        id: FunctionId(1),
        name: "update".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::String),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![parameter],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::String(StringExpression::Literal(
                "updated".to_string(),
            ))),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    let Statement::AssignProperty { value, .. } = &mut program.functions[0].blocks[0].statements[0]
    else {
        unreachable!("the fixture contains a property assignment")
    };
    *value = Rvalue::String(StringExpression::Call {
        span: Default::default(),
        function: FunctionId(1),
        args: vec![Rvalue::Class(ClassExpression::Local {
            class: ClassId(0),
            local: LocalId(0),
            transfer: false,
        })],
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a property write cannot borrow its whole receiver through a call");
    assert!(error
        .message
        .contains("uses its receiver local0 as a whole while that property is the destination"));
}

#[test]
fn shared_validator_enforces_property_and_receiver_mutability() {
    for (property_writable, receiver_writable, expected) in [
        (false, true, "mutates readonly property0"),
        (true, false, "uses readonly receiver local0"),
    ] {
        let mut program = class_program();
        let property = PropertyId {
            class: ClassId(0),
            index: 0,
        };
        program.classes[0].properties.push(Property {
            id: property,
            name: "text".to_string(),
            ty: Type::String,
            writable: property_writable,
            promoted: false,
            borrowed_source: None,
            access: doriac::ast::MemberAccess::External,
            inherited: false,
        });
        program.classes[0].layout =
            compute_class_layout(ClassId(0), [(property, FieldType::String)], 8);
        let mut receiver = class_local(0, ClassId(0));
        receiver.writable = receiver_writable;
        program.functions[0].locals.push(receiver);
        program.functions[0].blocks[0]
            .statements
            .push(Statement::AssignProperty {
                object: LocalId(0),
                property,
                value: Rvalue::String(StringExpression::Literal("changed".to_string())),
                kind: mir::PropertyWriteKind::Replace,
                span: Default::default(),
            });

        let error = doriac::mir_validation::validate_program(&program)
            .expect_err("property mutation requires both mutable property and receiver");
        assert!(
            error.message.contains(expected),
            "unexpected error: {error:?}"
        );
    }

    let mut program = class_new_program();
    let property = program.classes[0].properties[0].id;
    let Statement::AssignLocal {
        value: Rvalue::Class(ClassExpression::New { properties, .. }),
        ..
    } = &mut program.functions[0].blocks[0].statements[0]
    else {
        panic!("class new fixture");
    };
    properties.push(PropertyValue {
        property,
        source: PropertyValueSource::ConstructorArgument(0),
    });
    program.functions[1].blocks[0]
        .statements
        .push(Statement::AssignProperty {
            object: LocalId(0),
            property,
            value: Rvalue::String(StringExpression::Local(LocalId(1))),
            kind: mir::PropertyWriteKind::Replace,
            span: Default::default(),
        });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a readonly promoted property cannot be reassigned by its constructor");
    assert!(error
        .message
        .contains("readonly property0 is initialized before its constructor assigns it"));
}

#[test]
fn shared_validator_rejects_invalid_constructor_successors_without_panicking() {
    let mut program = class_new_program();
    let property = program.classes[0].properties[0].id;
    let Statement::AssignLocal {
        value: Rvalue::Class(ClassExpression::New { properties, .. }),
        ..
    } = &mut program.functions[0].blocks[0].statements[0]
    else {
        panic!("class new fixture");
    };
    properties.push(PropertyValue {
        property,
        source: PropertyValueSource::ConstructorBody,
    });
    program.functions[1].blocks[0].terminator = Terminator::Jump(BlockId(9));

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an invalid constructor successor must be rejected as malformed MIR");
    assert!(error.message.contains("BlockId block9 does not exist"));
}

#[test]
fn shared_validator_requires_constructors_to_return_void() {
    let mut program = class_new_program();
    program.functions[1].return_type = ReturnType::Value(Type::String);
    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("constructors cannot return values");
    assert!(error.message.contains("constructor") && error.message.contains("return void"));
}

#[test]
fn shared_validator_rejects_inconsistent_class_and_property_tables() {
    let mut wrong_class_slot = class_program();
    wrong_class_slot.classes[0].id = ClassId(1);
    let error = doriac::mir_validation::validate_program(&wrong_class_slot)
        .expect_err("class IDs must match their table slots");
    assert!(error.message.contains("class table slot 0"));

    let mut wrong_property_slot = class_new_program();
    wrong_property_slot.classes[0].properties[0].id.index = 1;
    let error = doriac::mir_validation::validate_program(&wrong_property_slot)
        .expect_err("property IDs must match their table slots");
    assert!(error.message.contains("property slot 0"));

    let mut wrong_layout = class_new_program();
    wrong_layout.classes[0].layout.size += 8;
    let error = doriac::mir_validation::validate_program(&wrong_layout)
        .expect_err("class layouts must be derived from property metadata");
    assert!(error.message.contains("layout does not match"));
}

#[test]
fn constructors_and_inherited_fields_cannot_forge_retained_source_access() {
    let source = r#"
open class Cursor implements Iterator<int> {
    function __construct(borrow List<int> $source) {}
    function hasCurrent(): bool { return true; }
    function getCurrent(): int { return $this->source[0]; }
    writable function advance(): void {}
}
class Child extends Cursor {
    function __construct(parameter List<int> $input) { parent::__construct($input); }
}
function main(): void {
    let $source = [7];
    let $child = new Child($source);
    echo $child->getCurrent();
}
"#;
    let mut program = doriac::lower_source_to_mir("inherited-retained-access.doria", source)
        .expect("valid inheritance should lower");
    doriac::mir_validation::validate_program(&program).unwrap();

    let mut forged_constructor = program.clone();
    let constructor = program
        .classes
        .iter()
        .find(|class| class.name == "Cursor")
        .and_then(|class| class.constructor)
        .expect("cursor constructor should exist");
    let plan = forged_constructor.functions[constructor.0]
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => Some(plan),
            _ => None,
        })
        .expect("cursor constructor should retain its input");
    assert!(!plan.constructs[0].writable);
    plan.constructs[0].writable = true;
    assert_malformed(
        &forged_constructor,
        "constructed source must borrow an input",
    );

    let child = program
        .classes
        .iter_mut()
        .find(|class| class.name == "Child")
        .expect("child class should exist");
    let field = &mut child.properties[0];
    assert_eq!(
        field.borrowed_source,
        Some(doriac::types::RetainedFieldAccess::Readonly),
    );
    field.borrowed_source = Some(doriac::types::RetainedFieldAccess::Writable);
    assert_malformed(&program, "class changes an inherited field");
}

#[test]
fn a_class_begins_with_its_parents_fields_and_its_ancestry_ends() {
    let source = r#"
open class Root {
    function __construct(int $first) {}
    function __destruct() { Ended::count += 1; }
}
open class Middle extends Root {
    function __construct(int $second) { parent::__construct(1); }
}
class Leaf extends Middle {
    function __construct(int $third) { parent::__construct(2); }
    function __destruct() { Ended::count += 1; }
}
class Ended { static writable int $count = 0; }
class Other { function reset(): void {} }
function main(): void {
    let $leaf = new Leaf(3);
    let $other = new Other();
    $other->reset();
    echo "{$leaf->first}{$leaf->second}{$leaf->third}\n";
}
"#;
    let program = doriac::lower_source_to_mir("ancestry.doria", source).unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let id = |name: &str| {
        let class = program.classes.iter().find(|class| class.name == name);
        class.unwrap().id
    };
    let (root, middle, leaf, other) = (id("Root"), id("Middle"), id("Leaf"), id("Other"));
    let rejects = |expected: &str, damage: &dyn Fn(&mut [mir::Class])| {
        let mut damaged = program.clone();
        damage(&mut damaged.classes);
        assert_malformed(&damaged, expected);
    };

    let ancestors = "class ancestors are not its parent and the parent's ancestors";
    rejects(ancestors, &|classes| classes[leaf.0].ancestors.clear());
    rejects(ancestors, &|classes| classes[leaf.0].ancestors.push(root));
    rejects(ancestors, &|classes| classes[leaf.0].parent = Some(root));
    rejects(ancestors, &|classes| {
        classes[middle.0].parent = Some(middle)
    });
    rejects("class without a parent inherits", &|classes| {
        classes[leaf.0].parent = None;
    });
    rejects("class derives from a closed class", &|classes| {
        classes[leaf.0].parent = Some(other);
        classes[leaf.0].ancestors = vec![other];
    });

    rejects("class omits an inherited field", &|classes| {
        classes[leaf.0].properties.truncate(1);
    });
    let changed = "class changes an inherited field";
    rejects(changed, &|classes| {
        classes[leaf.0].properties[0].ty = Type::String;
    });
    rejects(changed, &|classes| {
        classes[leaf.0].properties[1].writable = true;
    });
    rejects("class adds an inherited field", &|classes| {
        classes[leaf.0].properties[2].inherited = true;
    });

    rejects("does not run its Leaf::__construct", &|classes| {
        classes[leaf.0].constructor = None;
    });
    rejects("does not run its Root::__destruct", &|classes| {
        classes[root.0].destructor = None;
    });
    let reset = |function: &&mir::Function| function.name == "Other::reset";
    let ordinary = program.functions.iter().find(reset).unwrap().id;
    rejects(
        "destructor Other::reset is not its __destruct",
        &|classes| {
            classes[other.0].destructor = Some(ordinary);
        },
    );
}

/// An override that adds a setter stores into the field it inherits. The
/// field changes in that class and nowhere above it.
#[test]
fn only_a_class_that_adds_a_setter_can_change_a_field_its_parent_reads() {
    let source = r#"
open class Base<T> {
    open int $count = 1 { get => $this->count; }
    open int $limit = 2 { get => $this->limit; }
    open ?T $value = null { get => $this->value; }
}
open class Middle extends Base<string> {
    override writable int $count {
        get => $this->count;
        set (int $next) => $this->count = $next;
    }
}
class Leaf extends Middle {
    override writable ?string $value {
        get => $this->value;
        set (?string $next) => $this->value = $next;
    }
}
function main(): void {
    let $leaf = new Leaf();
    echo "{$leaf->count}{$leaf->limit}{$leaf->value ?? "none"}\n";
}
"#;
    // Nothing calls either setter.
    let program = doriac::lower_source_to_mir("setters.doria", source).unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let id = |name: &str| {
        let class = program.classes.iter().find(|class| class.name == name);
        class.unwrap().id
    };
    let (base, middle, leaf) = (id("Base<string>"), id("Middle"), id("Leaf"));
    let writable = |class: doriac::class_layout::ClassId| {
        let fields = program.classes[class.0].properties.iter();
        fields.map(|field| field.writable).collect::<Vec<_>>()
    };
    assert_eq!(writable(base), [false, false, false]);
    assert_eq!(writable(middle), [true, false, false]);
    assert_eq!(writable(leaf), [true, false, true]);

    let changed = "class changes an inherited field";
    let rejects = |expected: &str, damage: &dyn Fn(&mut [mir::Class])| {
        let mut damaged = program.clone();
        damage(&mut damaged.classes);
        assert_malformed(&damaged, expected);
    };
    // A child cannot lose a write its parent has, or that its setter needs.
    rejects(changed, &|classes| {
        classes[leaf.0].properties[0].writable = false;
    });
    rejects(changed, &|classes| {
        classes[middle.0].properties[0].writable = false;
    });
    // It cannot gain one without a setter, or from another field's setter.
    rejects(changed, &|classes| {
        classes[leaf.0].properties[1].writable = true;
    });
    rejects(changed, &|classes| {
        classes[middle.0].properties[1].writable = true;
        classes[leaf.0].properties[1].writable = true;
    });
    // The setter changes nothing else about the field.
    rejects(changed, &|classes| {
        classes[middle.0].properties[0].ty = Type::String;
    });

    let setter = program.classes[leaf.0].virtual_methods.len() - 1;
    let renamed = "limit::set".to_string();
    assert_eq!(
        program.classes[leaf.0].virtual_methods[setter].name,
        "value::set"
    );
    rejects(changed, &|classes| {
        classes[leaf.0].virtual_methods[setter].name = renamed.clone();
    });
    rejects(
        "virtual slot changes its inherited canonical identity",
        &|classes| {
            classes[leaf.0].virtual_methods[0].name = renamed.clone();
        },
    );
}

/// Neither class has fields, so only the ancestry rules can reject these.
#[test]
fn classes_without_fields_still_need_their_own_hierarchy() {
    let source =
        include_str!("../../../examples/native/main_stage34_inheritance_parent_static.doria");
    let program = doriac::lower_source_to_mir("parent-static.doria", source).unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let child = program
        .classes
        .iter()
        .position(|class| class.parent.is_some());
    let child = child.expect("the example derives a class");
    for unrelated in &program.classes {
        if Some(unrelated.id) == program.classes[child].parent {
            continue;
        }
        let mut damaged = program.clone();
        damaged.classes[child].parent = Some(unrelated.id);
        doriac::mir_validation::validate_program(&damaged)
            .expect_err("a class cannot derive from an unrelated class");
    }

    // A parent chain that never ends.
    let mut endless = program.clone();
    let (child, parent) = (ClassId(child), program.classes[child].parent.unwrap());
    endless.classes[child.0].is_open = true;
    endless.classes[parent.0].parent = Some(child);
    endless.classes[parent.0].ancestors = vec![child, parent];
    assert_malformed(
        &endless,
        "class ancestors are not its parent and the parent's ancestors",
    );
}

#[test]
fn writable_retained_field_uses_caller_storage_and_leaves_source_live() {
    let mut program = doriac::lower_source_to_mir(
        "writable-retained-field.doria",
        r#"
class Holder {
    function __construct(writable int $value) { $value = 2; }
    function read(): int { return $this->value; }
}
function main(): void {
    let writable $source = 1;
    { let $holder = new Holder($source); echo $holder->read(); }
    echo $source;
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();

    // Exercise the checked MIR representation before source admission.
    let class = program
        .classes
        .iter_mut()
        .find(|class| class.name == "Holder")
        .unwrap();
    let field = &mut class.properties[0];
    field.writable = false;
    field.borrowed_source = Some(doriac::types::RetainedFieldAccess::Writable);
    let property = field.id;
    class.layout = compute_class_layout(
        class.id,
        [(property, FieldType::RetainedPlace)],
        std::mem::size_of::<usize>() as u32,
    );
    let constructor = &mut program.functions[class.constructor.unwrap().0];
    let input = constructor.params[1];
    // A retained writable source lends its caller's place, as a `borrow
    // writable` promoted parameter does.
    constructor.parameter_modes[1] = mir::FunctionParameterMode::Writable;
    constructor.blocks[constructor.entry_block.0]
        .statements
        .insert(
            0,
            Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(
                mir::RetainedSourcesPlan {
                    constructs: vec![mir::RetainedSource {
                        local: input,
                        inherited: false,
                        writable: true,
                        lifetime: mir::RetainedLifetime::Cleanup,
                        owned_path: vec![],
                    }],
                    promotions: vec![(property, input)],
                    ..Default::default()
                },
            )),
        );
    doriac::mir_validation::validate_program(&program).unwrap();
    let result = doriac::mir_interpreter::interpret(&program).unwrap();
    assert_eq!(result.stdout, b"22");
    assert!(!doriac::codegen_cranelift::lower_mir_to_object(&program)
        .unwrap()
        .is_empty());
    #[cfg(feature = "llvm-backend")]
    assert!(!doriac::codegen_llvm::lower_mir_to_object(&program)
        .unwrap()
        .is_empty());

    let main = program
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .unwrap();
    let source = main
        .locals
        .iter()
        .find(|local| local.name == "source")
        .unwrap()
        .id;
    let holder = main
        .locals
        .iter()
        .find(|local| local.name == "holder")
        .unwrap()
        .id;
    let target = LocalId(main.locals.len());
    main.locals.push(Local {
        id: target,
        name: "_retained_read_probe".into(),
        ty: Type::Scalar(ScalarType::Integer(IntegerType::Int64)),
        writable: false,
        owned: false,
        synthetic: true,
        binding: None,
    });
    let entry = &mut main.blocks[main.entry_block.0];
    let construction = entry.statements.iter().position(|statement| {
        matches!(statement, Statement::AssignLocal { target, value: Rvalue::Class(ClassExpression::New { .. }) } if *target == holder)
    }).expect("wrapper construction should be in the entry block");
    entry.statements.insert(
        construction + 1,
        Statement::AssignLocal {
            target,
            value: Rvalue::Value(ValueExpression::Integer(IntegerExpression::Use {
                ty: IntegerType::Int64,
                operand: Operand::Local(source),
            })),
        },
    );
    assert_malformed(&program, "while a live value retains it");
}

#[test]
fn shared_validator_rejects_unknown_property_class_references() {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "missing".to_string(),
        ty: Type::Class(ClassId(99)),
        writable: false,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(property, FieldType::Class(ClassId(99)))],
        std::mem::size_of::<usize>() as u32,
    );

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("property types must reference declared classes");
    assert!(error.message.contains("ClassId class#99 does not exist"));
}

#[test]
fn shared_validator_rejects_unknown_classes_in_function_types() {
    let mut local = valid_void_program();
    local.functions[0].locals.push(class_local(0, ClassId(99)));
    let error = doriac::mir_validation::validate_program(&local)
        .expect_err("local types must reference declared classes");
    assert!(error.message.contains("ClassId class#99 does not exist"));

    let mut parameter = valid_void_program();
    parameter.functions.push(Function {
        id: FunctionId(1),
        name: "missingClassParameter".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(99))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    let error = doriac::mir_validation::validate_program(&parameter)
        .expect_err("parameter types must reference declared classes");
    assert!(error.message.contains("ClassId class#99 does not exist"));

    let mut returned = valid_void_program();
    returned.functions.push(Function {
        id: FunctionId(1),
        name: "missingClass".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![],
        parameter_modes: vec![],
        return_type: ReturnType::Value(Type::Class(ClassId(99))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Unreachable,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    let error = doriac::mir_validation::validate_program(&returned)
        .expect_err("return types must reference declared classes");
    assert!(error.message.contains("ClassId class#99 does not exist"));
}

#[test]
fn shared_validator_checks_lifecycle_metadata_even_when_unused() {
    let mut valid = class_program();
    valid.classes[0].destructor = Some(FunctionId(1));
    let mut receiver = class_local(0, ClassId(0));
    receiver.owned = false;
    valid.functions.push(Function {
        id: FunctionId(1),
        name: "Class0::__destruct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__destruct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![receiver],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    doriac::mir_validation::validate_program(&valid)
        .expect("well-formed lifecycle metadata should validate");

    let mut missing = valid.clone();
    missing.classes[0].destructor = Some(FunctionId(99));
    doriac::mir_validation::validate_program(&missing)
        .expect_err("lifecycle function IDs must exist");

    let mut wrong_receiver = valid.clone();
    wrong_receiver.functions[1].locals[0].ty = Type::Class(ClassId(1));
    let error = doriac::mir_validation::validate_program(&wrong_receiver)
        .expect_err("lifecycle receivers must use the owning class");
    assert!(error.message.contains("incompatible implicit receiver"));

    let mut owned_receiver = valid.clone();
    owned_receiver.functions[1].locals[0].owned = true;
    let error = doriac::mir_validation::validate_program(&owned_receiver)
        .expect_err("lifecycle receivers must remain borrowed");
    assert!(error.message.contains("implicit receiver as owned"));

    let mut wrong_return = valid;
    wrong_return.functions[1].return_type = ReturnType::Value(Type::String);
    let error = doriac::mir_validation::validate_program(&wrong_return)
        .expect_err("lifecycle functions must return void");
    assert!(error.message.contains("does not return void"));
}

#[test]
fn shared_validator_rejects_transfers_into_borrowed_class_parameters() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(1),
            args: vec![Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(0),
                transfer: true,
            })],
        });
    let mut borrowed = class_local(0, ClassId(0));
    borrowed.owned = false;
    program.functions.push(Function {
        id: FunctionId(1),
        name: "inspect".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![borrowed],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a transfer cannot masquerade as a borrowed call argument");
    assert!(error
        .message
        .contains("transfers argument 1 into a borrowed parameter"));
}

#[test]
fn shared_validator_rejects_borrows_into_owned_class_parameters() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(1),
            args: vec![Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(0),
                transfer: false,
            })],
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "consume".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an owned call parameter cannot receive a borrowed class value");
    assert!(error
        .message
        .contains("borrows argument 1 for an owned parameter"));
}

#[test]
fn shared_validator_rejects_owned_parameters_as_return_borrow_sources() {
    let mut program = class_program();
    program.functions.push(Function {
        id: FunctionId(1),
        name: "invalidBorrowReturn".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::Class(ClassId(0))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(0),
                transfer: false,
            })),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an owned parameter cannot escape as a borrowed return");
    assert!(error
        .message
        .contains("receives borrowed class local local0"));
}

#[test]
fn shared_validator_tracks_borrow_returning_outer_call_arguments() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(2),
            args: vec![
                Rvalue::Class(ClassExpression::Call {
                    class: ClassId(0),
                    function: FunctionId(1),
                    span: Default::default(),
                    args: vec![Rvalue::Class(ClassExpression::Local {
                        class: ClassId(0),
                        local: LocalId(0),
                        transfer: false,
                    })],
                    return_borrow: Some(doriac::mir::ReturnBorrow {
                        kind: mir::ReturnBorrowKind::Value,
                        source: doriac::mir::BorrowSource::Parameter(0),
                        writable: false,
                        lifetime: doriac::types::RetainedLifetime::LastUse,
                    }),
                }),
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
            ],
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "identity".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::Class(ClassId(0))),
        return_borrow: Some(mir::ReturnBorrow {
            kind: mir::ReturnBorrowKind::Value,
            source: mir::BorrowSource::Parameter(0),
            writable: false,
            lifetime: doriac::types::RetainedLifetime::LastUse,
        }),
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![borrowed_class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(0),
                transfer: false,
            })),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    program.functions.push(Function {
        id: FunctionId(2),
        name: "observeThenConsume".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed_class_local(0, ClassId(0)),
            class_local(1, ClassId(0)),
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a returned borrow must conflict with a later transfer in the outer call");
    assert!(
        error
            .message
            .contains("both borrows and transfers class local local0"),
        "{:?}",
        error.message,
    );
}

#[test]
fn shared_validator_rejects_duplicate_class_local_transfers_in_one_call() {
    let mut program = class_program();
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::CallVoid {
            span: Default::default(),
            function: FunctionId(1),
            args: vec![
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
                Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
            ],
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "consumeBoth".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(0)), class_local(1, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("one class local cannot satisfy two ownership-taking arguments");
    assert!(error
        .message
        .contains("transfers class local local0 more than once"));
}

#[test]
fn shared_validator_rejects_class_use_after_a_transfer_on_any_reachable_path() {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "label".to_string(),
        ty: Type::String,
        writable: false,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout =
        compute_class_layout(ClassId(0), [(property, FieldType::String)], 8);
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(0))];
    program.functions[0].blocks = vec![
        BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Branch {
                condition: doriac::mir::BoolExpression::Use {
                    operand: Operand::Scalar(ScalarValue::Bool(true)),
                },
                then_block: BlockId(1),
                else_block: BlockId(2),
            },
        },
        BasicBlock {
            id: BlockId(1),
            statements: vec![Statement::AssignLocal {
                target: LocalId(1),
                value: Rvalue::Class(ClassExpression::Local {
                    class: ClassId(0),
                    local: LocalId(0),
                    transfer: true,
                }),
            }],
            terminator: Terminator::Jump(BlockId(3)),
        },
        BasicBlock {
            id: BlockId(2),
            statements: vec![],
            terminator: Terminator::Jump(BlockId(3)),
        },
        BasicBlock {
            id: BlockId(3),
            statements: vec![Statement::EchoString(StringExpression::Property {
                object: LocalId(0),
                property,
            })],
            terminator: Terminator::ReturnVoid,
        },
    ];

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a class local moved on one predecessor is unavailable at the join");
    assert!(error
        .message
        .contains("uses class local local0 after its ownership ended"));
}

#[test]
fn shared_validator_rejects_borrowed_class_rvalues_in_owning_slots() {
    let mut assignment = class_program();
    assignment.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(0))];
    assignment.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(1),
                transfer: false,
            }),
        });
    let error = doriac::mir_validation::validate_program(&assignment)
        .expect_err("an owned class local cannot receive a borrowed class rvalue");
    assert!(error
        .message
        .contains("class assignment to local0 receives borrowed class local local1"));

    let mut returned = class_program();
    returned.functions.push(Function {
        id: FunctionId(1),
        name: "borrowedReturn".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![],
        parameter_modes: vec![],
        return_type: ReturnType::Value(Type::Class(ClassId(0))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![class_local(0, ClassId(0))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::Class(ClassExpression::Local {
                class: ClassId(0),
                local: LocalId(0),
                transfer: false,
            })),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    let error = doriac::mir_validation::validate_program(&returned)
        .expect_err("a class return must transfer ownership");
    assert!(error
        .message
        .contains("return from borrowedReturn receives borrowed class local local0"));
}

#[test]
fn shared_validator_requires_owned_nullable_class_property_values() {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "box".to_string(),
        ty: Type::NullableClass(ClassId(1)),
        writable: true,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(property, FieldType::NullableClass(ClassId(1)))],
        8,
    );
    let mut receiver = class_local(0, ClassId(0));
    receiver.writable = true;
    program.functions[0].locals = vec![receiver, class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignProperty {
            object: LocalId(0),
            property,
            value: Rvalue::NullableClass(NullableClassExpression::Class(ClassExpression::Local {
                class: ClassId(1),
                local: LocalId(1),
                transfer: false,
            })),
            kind: mir::PropertyWriteKind::Replace,
            span: Default::default(),
        });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("an owning nullable-class property cannot store a borrowed value");
    assert!(error
        .message
        .contains("assignment to property0 receives borrowed class local local1"));
}

#[test]
fn shared_validator_treats_promoted_nullable_class_arguments_as_transfers() {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "box".to_string(),
        ty: Type::NullableClass(ClassId(1)),
        writable: false,
        promoted: true,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(property, FieldType::NullableClass(ClassId(1)))],
        8,
    );
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![PropertyValue {
                    property,
                    source: PropertyValueSource::ConstructorArgument(0),
                }],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::NullableClass(NullableClassExpression::Class(
                    ClassExpression::Local {
                        class: ClassId(1),
                        local: LocalId(1),
                        transfer: false,
                    },
                ))],
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Holder::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed_class_local(0, ClassId(0)),
            Local {
                id: LocalId(1),
                name: "box".to_string(),
                ty: Type::NullableClass(ClassId(1)),
                writable: false,
                synthetic: false,
                binding: None,
                owned: false,
            },
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("a promoted nullable-class property requires an owned argument");
    assert!(error
        .message
        .contains("call to Holder::__construct argument 1 receives borrowed class local local1"));
}

#[test]
fn shared_validator_checks_nullable_class_property_references() {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "missing".to_string(),
        ty: Type::NullableClass(ClassId(99)),
        writable: false,
        promoted: false,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout = compute_class_layout(
        ClassId(0),
        [(property, FieldType::NullableClass(ClassId(99)))],
        8,
    );

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("nullable-class properties must reference declared classes");
    assert!(error.message.contains("class#99 does not exist"));
}

#[test]
fn shared_validator_rejects_cleanup_and_assignment_of_borrowed_class_locals() {
    let mut drop_program = class_program();
    let mut borrowed = class_local(0, ClassId(0));
    borrowed.owned = false;
    drop_program.functions[0].locals.push(borrowed.clone());
    drop_program.functions[0].blocks[0]
        .statements
        .push(Statement::DropClass {
            local: LocalId(0),
            class: ClassId(0),
            runs_destructor: true,
        });
    let error = doriac::mir_validation::validate_program(&drop_program)
        .expect_err("borrowed locals have no cleanup obligation");
    assert!(error.message.contains("references borrowed local0"));

    let mut assign_program = class_program();
    assign_program.functions[0].locals.push(borrowed);
    assign_program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![],
                constructor: None,
                args: vec![],
            }),
        });
    let error = doriac::mir_validation::validate_program(&assign_program)
        .expect_err("borrowed class slots cannot become owners through assignment");
    assert!(error
        .message
        .contains("borrowed class local0 receives an owning value"));
}

#[test]
fn shared_validator_rejects_mismatched_shared_reference_operations() {
    let mut program = class_program();
    program.functions.push(Function {
        id: FunctionId(1),
        name: "wrongShare".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::SharedReference(doriac::mir::SharedPayload::Class(
            ClassId(1),
        ))),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![Local {
            id: LocalId(0),
            name: "value".to_string(),
            ty: Type::SharedReference(doriac::mir::SharedPayload::Class(ClassId(0))),
            writable: false,
            synthetic: false,
            binding: None,
            owned: false,
        }],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::SharedReference(
                SharedReferenceExpression::Share {
                    payload: doriac::mir::SharedPayload::Class(ClassId(1)),
                    value: Box::new(SharedReferenceExpression::Local {
                        payload: doriac::mir::SharedPayload::Class(ClassId(0)),
                        local: LocalId(0),
                        transfer: false,
                    }),
                },
            )),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("share must preserve the payload class identity");
    assert!(error.message.contains("share changes payload class"));
}

#[test]
fn shared_validator_rejects_mismatched_weak_acquisition_and_drop() {
    let mut program = class_program();
    program.functions[0].locals.push(Local {
        id: LocalId(0),
        name: "weak".to_string(),
        ty: Type::WeakReference(doriac::mir::SharedPayload::Class(ClassId(0))),
        writable: false,
        synthetic: false,
        binding: None,
        owned: true,
    });
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::WeakReference(WeakReferenceExpression::Create {
                payload: doriac::mir::SharedPayload::Class(ClassId(0)),
                value: Box::new(SharedReferenceExpression::New {
                    payload: doriac::mir::SharedPayload::Class(ClassId(0)),
                    value: Box::new(Rvalue::Class(ClassExpression::New {
                        span: Default::default(),
                        class: ClassId(0),
                        concrete_class: ClassId(0),
                        properties: vec![],
                        constructor: None,
                        args: vec![],
                    })),
                }),
            }),
        });
    program.functions[0].blocks[0]
        .statements
        .push(Statement::DropWeakReference {
            local: LocalId(0),
            payload: doriac::mir::SharedPayload::Class(ClassId(1)),
        });

    let error = doriac::mir_validation::validate_program(&program)
        .expect_err("weak-reference drop must use its handle's payload class");
    assert!(error.message.contains("weak-reference drop"));

    let mut acquire = class_program();
    acquire.functions.push(Function {
        id: FunctionId(1),
        name: "wrongAcquire".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Value(Type::NullableSharedReference(
            doriac::mir::SharedPayload::Class(ClassId(1)),
        )),
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![Local {
            id: LocalId(0),
            name: "weak".to_string(),
            ty: Type::WeakReference(doriac::mir::SharedPayload::Class(ClassId(0))),
            writable: false,
            synthetic: false,
            binding: None,
            owned: false,
        }],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::Return(Rvalue::NullableSharedReference(
                NullableSharedReferenceExpression::Acquire {
                    payload: doriac::mir::SharedPayload::Class(ClassId(1)),
                    value: Box::new(WeakReferenceExpression::Local {
                        payload: doriac::mir::SharedPayload::Class(ClassId(0)),
                        local: LocalId(0),
                        transfer: false,
                    }),
                },
            )),
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    let error = doriac::mir_validation::validate_program(&acquire)
        .expect_err("weak acquisition must preserve the payload class identity");
    assert!(error
        .message
        .contains("weak acquisition changes payload class"));
}

fn decimal_spec() -> FormatSpec {
    FormatSpec {
        conversion: FormatConversion::Decimal,
        width: None,
        precision: None,
        left_align: false,
        zero_pad: false,
    }
}

fn display_spec() -> FormatSpec {
    FormatSpec {
        conversion: FormatConversion::Display,
        width: None,
        precision: None,
        left_align: false,
        zero_pad: false,
    }
}

#[test]
fn shared_validator_keeps_compiler_known_origins_separate_from_authored_sources() {
    let mut compiler_known = valid_void_program();
    let mut helper = compiler_known.functions[0].clone();
    helper.id = FunctionId(1);
    helper.name = "compilerKnownHelper".to_string();
    helper.source_span =
        doriac::source::Span::in_source(doriac::compiler_known_io::SYNTHETIC_SOURCE_ID, 0, 1);
    compiler_known.functions.push(helper);
    doriac::mir_validation::validate_program(&compiler_known)
        .expect("reserved compiler-known origins do not require a fake source unit");

    let mut missing_authored = valid_void_program();
    let mut helper = missing_authored.functions[0].clone();
    helper.id = FunctionId(1);
    helper.name = "missingAuthoredHelper".to_string();
    helper.source_span = doriac::source::Span::in_source(doriac::source::SourceId(900), 0, 1);
    missing_authored.functions.push(helper);
    assert_malformed(&missing_authored, "function references a missing source");
}

#[test]
fn shared_validator_rejects_malformed_compilation_graph_tables() {
    let valid = valid_void_program();

    let mut duplicate_source = valid.clone();
    duplicate_source
        .sources
        .push(duplicate_source.sources[0].clone());
    assert_malformed(&duplicate_source, "source0 appears more than once");

    let mut missing_package = valid.clone();
    missing_package.packages.clear();
    assert_malformed(&missing_package, "belongs to missing package");

    let mut missing_entry_source = valid.clone();
    missing_entry_source.selected_target.entry_source = Some(doriac::names::SourceIdentity(
        "standalone:missing.doria".to_string(),
    ));
    assert_malformed(
        &missing_entry_source,
        "selected entry source does not exist",
    );

    let mut library_with_entry = valid;
    library_with_entry.selected_target.kind = doriac::build_plan::TargetKind::Library;
    assert_malformed(&library_with_entry, "library graph carries a process entry");
}

fn valid_void_program() -> Program {
    Program {
        sources: vec![doriac::mir::SourceUnit::standalone("<test>", "")],
        packages: vec![doriac::mir::PackageUnit::standalone()],
        selected_target: doriac::mir::SelectedTarget::standalone("<test>"),
        enums: Vec::new(),
        source: doriac::source::SourceFile::new("<test>", ""),
        compilation_context: doriac::names::CompilationContext::standalone("<test>"),
        namespace: None,
        global_symbols: doriac::names::GlobalSymbolFacts::default(),
        classes: vec![],
        collection_types: vec![],
        interface_types: vec![mir::InterfaceType::error()],
        interface_vtables: Vec::new(),
        statics: vec![],
        constants: vec![],
        error_descriptors: Vec::new(),
        error_origins: Vec::new(),
        function_types: Vec::new(),
        closure_descriptors: Vec::new(),
        closure_environment_layouts: Vec::new(),
        foreign_aggregates: Vec::new(),
        pointer_types: Vec::new(),
        c_entries: Vec::new(),
        companion: Default::default(),
        readable: Default::default(),
        escape: doriac::mir::escape::EscapeFacts::default(),
        holds_native_storage: false,
        operates_standard_device: false,
        functions: vec![Function {
            id: FunctionId(0),
            name: "main".to_string(),
            source_span: Default::default(),
            method: None,
            diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
            type_arguments: Vec::new(),
            virtual_slot: None,
            receiver_mode: None,
            params: Vec::new(),
            parameter_modes: Vec::new(),
            return_type: ReturnType::Void,
            return_borrow: None,
            required_checked_effects: Vec::new(),
            ambient_checked_effects: Vec::new(),
            test_assertion_checked_effects: Vec::new(),
            checked_effects: Vec::new(),
            locals: Vec::new(),
            blocks: vec![BasicBlock {
                id: BlockId(0),
                statements: Vec::new(),
                terminator: Terminator::ReturnVoid,
            }],
            entry_block: BlockId(0),
            unsafe_regions: Vec::new(),
            structure: doriac::mir::StructurePlan::default(),
            closure: None,
        }],
        selected_entry: Some(FunctionId(0)),
        entry: FunctionId(0),
    }
}

fn class_program() -> Program {
    let mut program = valid_void_program();
    program.classes = [ClassId(0), ClassId(1)]
        .into_iter()
        .map(|id| Class {
            id,
            name: format!("Class{}", id.0),
            declaration_name: format!("Class{}", id.0),
            arguments: Vec::new(),
            source_span: Default::default(),
            is_open: false,
            constructed: true,
            implementations_reached: true,
            parent: None,
            ancestors: Vec::new(),
            virtual_methods: Vec::new(),
            properties: vec![],
            layout: compute_class_layout(id, [], 8),
            constructor: None,
            destructor: None,
            error_descriptor: None,
            error_origin_offset: None,
            runtime_payload: None,
        })
        .collect();
    program
}

fn class_local(index: usize, class: ClassId) -> Local {
    Local {
        id: LocalId(index),
        name: format!("class{index}"),
        ty: Type::Class(class),
        writable: false,
        synthetic: false,
        binding: None,
        owned: true,
    }
}

fn nullable_class_local(index: usize, class: ClassId) -> Local {
    let mut local = class_local(index, class);
    local.ty = Type::NullableClass(class);
    local
}

fn borrowed_class_local(index: usize, class: ClassId) -> Local {
    let mut local = class_local(index, class);
    local.owned = false;
    local
}

/// The first class's constructor or destructor.
fn lifecycle_method(name: &str) -> Option<mir::MethodIdentity> {
    Some(mir::MethodIdentity {
        class: ClassId(0),
        name: name.to_string(),
        access: doriac::ast::MemberAccess::External,
        direct_entry_of: None,
        return_adapter: None,
        virtual_family: None,
    })
}

fn class_new_program() -> Program {
    let mut program = class_program();
    let property = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: property,
        name: "text".to_string(),
        ty: Type::String,
        writable: false,
        promoted: true,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout =
        compute_class_layout(ClassId(0), [(property, FieldType::String)], 8);
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals.push(class_local(0, ClassId(0)));
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::String(StringExpression::Literal(
                    "value".to_string(),
                ))],
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Message::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed_class_local(0, ClassId(0)),
            Local {
                id: LocalId(1),
                name: "text".to_string(),
                ty: Type::String,
                writable: false,
                synthetic: false,
                binding: None,
                owned: false,
            },
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    program
}

fn promoted_class_alias_program() -> (Program, PropertyId) {
    let mut program = class_program();
    let child = PropertyId {
        class: ClassId(0),
        index: 0,
    };
    program.classes[0].properties.push(Property {
        id: child,
        name: "child".to_string(),
        ty: Type::Class(ClassId(1)),
        writable: true,
        promoted: true,
        borrowed_source: None,
        access: doriac::ast::MemberAccess::External,
        inherited: false,
    });
    program.classes[0].layout =
        compute_class_layout(ClassId(0), [(child, FieldType::Class(ClassId(1)))], 8);
    program.classes[0].constructor = Some(FunctionId(1));
    program.functions[0].locals = vec![class_local(0, ClassId(0)), class_local(1, ClassId(1))];
    program.functions[0].blocks[0]
        .statements
        .push(Statement::AssignLocal {
            target: LocalId(0),
            value: Rvalue::Class(ClassExpression::New {
                span: Default::default(),
                class: ClassId(0),
                concrete_class: ClassId(0),
                properties: vec![PropertyValue {
                    property: child,
                    source: PropertyValueSource::ConstructorArgument(0),
                }],
                constructor: Some(FunctionId(1)),
                args: vec![Rvalue::Class(ClassExpression::Local {
                    class: ClassId(1),
                    local: LocalId(1),
                    transfer: true,
                })],
            }),
        });
    program.functions.push(Function {
        id: FunctionId(1),
        name: "Parent::__construct".to_string(),
        source_span: Default::default(),
        method: lifecycle_method("__construct"),
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0), LocalId(1)],
        parameter_modes: vec![
            FunctionParameterMode::Readonly,
            FunctionParameterMode::Readonly,
        ],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![
            borrowed_class_local(0, ClassId(0)),
            borrowed_class_local(1, ClassId(1)),
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    program.functions.push(Function {
        id: FunctionId(2),
        name: "inspect".to_string(),
        source_span: Default::default(),
        method: None,
        diagnostic_frame: doriac::mir::DiagnosticFrame::Authored,
        type_arguments: Vec::new(),
        virtual_slot: None,
        receiver_mode: None,
        params: vec![LocalId(0)],
        parameter_modes: vec![FunctionParameterMode::Readonly],
        return_type: ReturnType::Void,
        return_borrow: None,
        required_checked_effects: Vec::new(),
        ambient_checked_effects: Vec::new(),
        test_assertion_checked_effects: Vec::new(),
        checked_effects: Vec::new(),
        locals: vec![borrowed_class_local(0, ClassId(1))],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            statements: vec![],
            terminator: Terminator::ReturnVoid,
        }],
        entry_block: BlockId(0),
        unsafe_regions: Vec::new(),
        structure: doriac::mir::StructurePlan::default(),
        closure: None,
    });
    (program, child)
}

#[test]
fn a_direct_entry_names_the_virtual_method_whose_body_it_runs() {
    let program = doriac::lower_source_to_mir(
        "direct-entry.doria",
        r#"
open class Shape {
    open function area(): int { return 1; }
}
class Square extends Shape {
    override function area(): int { return 4; }
}
function main(): void {
    Shape $shape = new Square();
    echo $shape->area() . "\n";
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let direct = program
        .functions
        .iter()
        .position(|function| {
            function
                .method
                .as_ref()
                .is_some_and(|method| method.direct_entry_of.is_some())
        })
        .expect("a virtual method has a direct entry");
    let virtual_id = program.functions[direct]
        .method
        .as_ref()
        .and_then(|method| method.direct_entry_of)
        .unwrap();
    assert!(program.functions[virtual_id.0].virtual_slot.is_some());

    let mut corrupt = program.clone();
    corrupt.functions[direct]
        .method
        .as_mut()
        .unwrap()
        .direct_entry_of = Some(corrupt.functions[direct].id);
    assert_malformed(&corrupt, "is no direct entry of");

    let main = corrupt.entry;
    let mut corrupt = program.clone();
    corrupt.functions[direct]
        .method
        .as_mut()
        .unwrap()
        .direct_entry_of = Some(main);
    assert_malformed(&corrupt, "is no direct entry of");
}
