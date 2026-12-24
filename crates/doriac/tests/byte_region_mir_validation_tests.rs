use doriac::mir::{self, ByteRegionKind, Rvalue, Statement, Type};
use doriac::numeric::{IntegerType, IntegerValue};

fn lower(body: &str) -> mir::Program {
    let source =
        format!("use Doria\\Std\\Io\\ByteRegion;\nuse Doria\\Std\\Io\\WritableByteRegion;\n{body}");
    doriac::lower_source_to_mir("region-mir.doria", &source).unwrap_or_else(|errors| {
        let hir = doriac::lower_source("region-mir.doria", &source).unwrap();
        let mir = doriac::mir_lowering::lower_program(&hir).unwrap();
        panic!("{source}\n{errors:#?}\n{mir}")
    })
}

fn main(program: &mut mir::Program) -> &mut mir::Function {
    program
        .functions
        .iter_mut()
        .find(|function| function.name == "main")
        .unwrap()
}

fn local(function: &mir::Function, name: &str) -> mir::LocalId {
    function
        .locals
        .iter()
        .find(|local| local.name == name)
        .unwrap()
        .id
}

fn insert_after_assignment(
    function: &mut mir::Function,
    target: mir::LocalId,
    added: Vec<Statement>,
) {
    for block in &mut function.blocks {
        if let Some(index) = block.statements.iter().position(|statement|
            matches!(statement, Statement::AssignLocal { target: found, .. } if *found == target)) {
            block.statements.splice(index + 1..index + 1, added);
            return;
        }
    }
    panic!("fixture local has no assignment");
}

fn reject(program: &mir::Program, expected: &str) {
    let error = doriac::mir_validation::validate_program(program)
        .expect_err("forged MIR must be rejected before execution");
    assert!(
        error.message.contains(expected),
        "expected {expected:?}: {error:?}"
    );
}

fn integer(ty: IntegerType, bits: u64) -> Rvalue {
    Rvalue::Value(mir::ValueExpression::Integer(
        mir::IntegerExpression::constant(IntegerValue::from_bits(ty, bits)),
    ))
}

fn byte_write(bytes: mir::LocalId) -> Statement {
    Statement::AssignCollectionIndex {
        collection: bytes,
        positional: true,
        index: integer(IntegerType::Int64, 0),
        value: integer(IntegerType::UInt8, 7),
        index_span: doriac::source::Span::new(0, 0),
    }
}

#[test]
fn collection_region_projections_cannot_forge_storage_lifetimes_or_capabilities() {
    let source = r#"
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    {
        List<ByteRegion> $items = [$bytes->getRegion(0, 1)];
        let $selected = $items[0];
        echo $selected[0];
    }
    $bytes[0] = 9;
}
"#;
    let mut program = lower(source);
    let function = main(&mut program);
    let bytes = local(function, "bytes");
    let selected = local(function, "selected");
    insert_after_assignment(function, selected, vec![byte_write(bytes)]);
    reject(&program, "retains it");

    let mut program = lower(source);
    let function = main(&mut program);
    let selected = local(function, "selected");
    let mut changed = false;
    for statement in function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
    {
        if let Statement::AssignLocal {
            target,
            value: Rvalue::Region(mir::RegionExpression::CollectionIndex { kind, .. }),
        } = statement
        {
            if *target == selected {
                *kind = mir::RegionType::bytes(ByteRegionKind::Writable);
                changed = true;
            }
        }
    }
    assert!(changed);
    reject(&program, "capability");
}

#[test]
fn region_returns_preserve_view_loans_not_owned_container_contents() {
    for ty in [
        "ByteRegion",
        "?ByteRegion",
        "WritableByteRegion",
        "?WritableByteRegion",
    ] {
        for expression in ["$view", "$call($view)"] {
            let mut program = lower(&format!(
                "function forward(function(take {ty}): {ty} $call, take {ty} $view): {ty} {{ return {expression}; }} function main(): void {{ let $reach = function(function(take {ty}): {ty} $call, take {ty} $view): {ty} {{ return forward($call, $view); }}; }}"
            ));
            doriac::mir_validation::validate_program(&program).unwrap();
            let function = program
                .functions
                .iter_mut()
                .find(|f| f.name == "forward")
                .unwrap();
            let input = local(function, "view");
            let plan = function
                .blocks
                .iter_mut()
                .flat_map(|b| &mut b.statements)
                .find_map(|statement| match statement {
                    Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => {
                        Some(plan)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(
                plan.returned_storage
                    .as_ref()
                    .is_none_or(|storage| storage.inputs.is_empty()),
                "{ty}: {plan:?}"
            );
            assert!(plan
                .returns
                .iter()
                .any(|source| source.local == input && source.inherited));
            plan.returned_storage
                .get_or_insert_with(Default::default)
                .inputs
                .push(input);
            reject(&program, "returned storage");
        }
    }
}

#[test]
fn finite_repeated_retained_paths_and_recursive_contracts_validate_independently() {
    let program = lower(
        r#"
class Link {
    writable Link $next;
    writable Bytes $left = Bytes::allocate(4);
    writable Bytes $right = Bytes::allocate(4);
    function __construct(parameter take Link $next) { $this->next = $next; }
}

function one(writable Link $link): WritableByteRegion {
    return $link->next->left->getWritableRegion(0, 4);
}
function two(writable Link $link): WritableByteRegion { return one($link->next); }
function recursive(writable Link $link, bool $stop): WritableByteRegion {
    if ($stop) { return $link->left->getWritableRegion(0, 4); }
    return recursive($link->next, true);
}
function mutual(writable Link $link, bool $stop): WritableByteRegion {
    if ($stop) { return $link->left->getWritableRegion(0, 4); }
    return forward($link->next, true);
}
function forward(writable Link $link, bool $stop): WritableByteRegion {
    return mutual($link, $stop);
}
function finite(writable Link $link): void {
    let writable $view = two($link);
    $link->next->next->right[0] = 1;
    echo $view[0];
}
function main(): void {
    let $reach = function(writable Link $link): void {
        finite($link);
        { let $recursive = recursive($link, false); }
        { let $mutual = mutual($link, false); }
    };
}
"#,
    );
    doriac::mir_validation::validate_program(&program).unwrap();
    let two = program
        .functions
        .iter()
        .find(|function| function.name == "two")
        .unwrap();
    let plan = two
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| {
            if let Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) =
                statement
            {
                Some(plan)
            } else {
                None
            }
        })
        .unwrap();
    assert!(plan.returns.iter().any(|source| {
        source.owned_path.len() == 3 && source.owned_path[0] == source.owned_path[1]
    }));
}

#[test]
fn erased_receivers_preserve_inherited_retained_field_paths() {
    let program = lower(
        r#"
interface Reader { function(): uint8 $callback { get; } }
function make(Bytes $buffer): function(): uint8 { return fn() with ($buffer) => $buffer[0]; }
open class Base {
    Bytes $buffer = Bytes::allocate(4);
    function(): uint8 $callback { get => make($this->buffer); }
}
class Owner extends Base implements Reader {}
function forward(Reader $owner): function(): uint8 {
    return $owner->callback;
}
function main(): void {
    let $owner = new Owner();
    let $callback = forward($owner);
    echo $callback();
}
"#,
    );
    doriac::mir_validation::validate_program(&program).unwrap();
    let base = program
        .classes
        .iter()
        .find(|class| class.name == "Base")
        .unwrap()
        .id;
    assert!(program.functions.iter().any(|function| {
        function.name.contains("interface-entry") && function.blocks.iter().flat_map(|block| &block.statements).any(|statement| {
            matches!(statement, Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan))
                if plan.returns.iter().any(|source| source.owned_path.first().is_some_and(|field| field.class == base)))
        })
    }), "erased entry must transport the resolved inherited storage path");
}

#[test]
fn forged_field_traversal_on_a_cfg_cycle_terminates_without_a_depth_cap() {
    let mut program = lower(
        r#"
class Link {
    Link $next;
    function __construct(parameter take Link $next) { $this->next = $next; }
}
function identity(Link $link): Link { return $link; }
function walk(Link $link, bool $keep): void {
    let $cursor = identity($link);
    let $step = identity($link);
    while ($keep) {}
}
function main(): void {
    let $reach = function(Link $link): void { walk($link, false); };
}
"#,
    );
    let class = program
        .classes
        .iter()
        .find(|class| class.name == "Link")
        .unwrap();
    let next = class
        .properties
        .iter()
        .find(|property| property.name == "next")
        .unwrap()
        .id;
    let class = class.id;
    let function = program
        .functions
        .iter_mut()
        .find(|function| function.name == "walk")
        .unwrap();
    let cursor = local(function, "cursor");
    let step = local(function, "step");
    let link = function.params[0];
    for statement in function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
    {
        if let Statement::AssignLocal { target, value } = statement {
            if *target == cursor || *target == step {
                *value = Rvalue::Class(mir::ClassExpression::Local {
                    class,
                    local: link,
                    transfer: false,
                });
            }
        }
    }
    let header = function
        .blocks
        .iter()
        .find_map(|block| {
            matches!(block.terminator, mir::Terminator::Branch { .. }).then_some(block.id)
        })
        .unwrap();
    let body = function
        .blocks
        .iter_mut()
        .find(|block| {
            block.id != function.entry_block && block.terminator == mir::Terminator::Jump(header)
        })
        .expect("loop has an executable backedge");
    body.statements.push(Statement::AssignLocal {
        target: step,
        value: Rvalue::Class(mir::ClassExpression::Property {
            class,
            object: cursor,
            property: next,
        }),
    });
    body.statements.push(Statement::AssignLocal {
        target: cursor,
        value: Rvalue::Class(mir::ClassExpression::Local {
            class,
            local: step,
            transfer: false,
        }),
    });
    // Readonly user bindings cannot be reassigned; retain that structural
    // rejection before testing legal compiler-generated control-flow slots.
    reject(&program, "must have exactly one reachable initializer");
    let function = program
        .functions
        .iter_mut()
        .find(|function| function.name == "walk")
        .unwrap();
    function.locals[cursor.0].synthetic = true;
    function.locals[step.0].synthetic = true;
    // Omit a source ownership summary: the independent proof must converge
    // from actual cyclic MIR, not trust frontend rejection or a depth limit.
    doriac::mir_validation::validate_program(&program).unwrap();
}

fn owned_field_fixture() -> mir::Program {
    lower(
        r#"
class Buffers {
    writable Bytes $left = Bytes::allocate(4);
    writable Bytes $right = Bytes::allocate(4);
}
class Owner { writable Buffers $buffers = new Buffers(); }
function region(writable Owner $owner): WritableByteRegion {
    return $owner->buffers->left->getWritableRegion(0, 4);
}
function main(): void {
    let writable $owner = new Owner();
    let writable $view = region($owner);
    $owner->buffers->right[0] = 1;
    echo $view[0];
}
"#,
    )
}

#[test]
fn independently_owned_nested_fields_validate_without_source_effect_exemptions() {
    let program = owned_field_fixture();
    doriac::mir_validation::validate_program(&program).unwrap();
    let region = program
        .functions
        .iter()
        .find(|function| function.name == "region")
        .unwrap();
    let plan = region
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find_map(|statement| {
            if let Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) =
                statement
            {
                Some(plan)
            } else {
                None
            }
        })
        .unwrap();
    assert!(plan
        .returns
        .iter()
        .any(|source| source.owned_path.len() == 2));
}

#[test]
fn forged_retained_contract_cannot_claim_an_unrelated_sibling_field() {
    let mut program = owned_field_fixture();
    let right = program
        .classes
        .iter()
        .find(|class| class.name == "Buffers")
        .unwrap()
        .properties
        .iter()
        .find(|property| property.name == "right")
        .unwrap()
        .id;
    let function = program
        .functions
        .iter_mut()
        .find(|function| function.name == "region")
        .unwrap();
    let mut changed = 0;
    for statement in function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
    {
        if let Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) = statement {
            for source in &mut plan.returns {
                assert_eq!(source.owned_path.len(), 2);
                source.owned_path[1] = right;
                changed += 1;
            }
        }
    }
    assert_eq!(changed, 1);
    reject(&program, "return loses or outlives a retained source loan");
}

#[test]
fn forged_nested_alias_cannot_write_the_same_selected_field() {
    let mut program = owned_field_fixture();
    let left = program
        .classes
        .iter()
        .find(|class| class.name == "Buffers")
        .unwrap()
        .properties
        .iter()
        .find(|property| property.name == "left")
        .unwrap()
        .id;
    let function = main(&mut program);
    let mut changed = 0;
    for statement in function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
    {
        if let Statement::AssignLocal {
            value: Rvalue::Collection(mir::CollectionExpression::Property { property, .. }),
            ..
        } = statement
        {
            *property = left;
            changed += 1;
        }
    }
    assert_eq!(changed, 1);
    reject(&program, "retains it");
}

#[test]
fn forged_parent_drop_remains_blocked_during_a_nested_field_loan() {
    let mut program = owned_field_fixture();
    let function = main(&mut program);
    let owner = local(function, "owner");
    let view = local(function, "view");
    let drop = function
        .blocks
        .iter()
        .flat_map(|block| &block.statements)
        .find(
            |statement| matches!(statement, Statement::DropClass { local, .. } if *local == owner),
        )
        .expect("owning parent has ordinary cleanup")
        .clone();
    insert_after_assignment(function, view, vec![drop]);
    reject(&program, "after its ownership ended");
}

#[test]
fn nested_sibling_arguments_and_materialized_aliases_use_physical_paths() {
    for body in [
        "touch($tree->first->left, $tree->first->right);",
        "touch($tree->first->left, $tree->second->left);",
        "let $left = identity($tree->first->left); observe($left, $tree->first->right); echo $left->value;",
        "$tree->first->left->value = $tree->first->right->value;",
    ] {
        let program = lower(&format!(
            r#"
class Cell {{ writable int $value = 0; }}
class Branch {{
    writable Cell $left = new Cell();
    writable Cell $right = new Cell();
}}
class Tree {{
    writable Branch $first = new Branch();
    writable Branch $second = new Branch();
}}
function touch(writable Cell $left, writable Cell $right): void {{}}
function observe(Cell $left, writable Cell $right): void {{}}
function identity(Cell $cell): Cell {{ return $cell; }}
function route(writable Tree $tree): void {{ {body} }}
function main(): void {{
    let $reach = function(writable Tree $tree): void {{ route($tree); }};
}}
"#
        ));
        doriac::mir_validation::validate_program(&program)
            .unwrap_or_else(|error| panic!("{body}: {error:?}"));
    }
}

fn copy_fixture() -> mir::Program {
    lower(
        r#"
function main(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    {
        ByteRegion $view = $bytes->getRegion(0, 2);
        ByteRegion $copy = $view;
        let $used = $copy[0];
    }
    $bytes[0] = 7;
}
"#,
    )
}

fn writable_fixture() -> mir::Program {
    lower(
        r#"
function main(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    {
        writable WritableByteRegion $view = $bytes->getWritableRegion(0, 2);
        $view[0] = 3;
    }
    $bytes[0] = 7;
}
"#,
    )
}

#[test]
fn readonly_region_snapshots_keep_storage_without_borrowing_the_descriptor() {
    for nullable in [false, true] {
        let ty = if nullable {
            "?ByteRegion"
        } else {
            "ByteRegion"
        };
        let subregion = if nullable {
            "$view?->getRegion(0, 1)"
        } else {
            "$view->getRegion(0, 1)"
        };
        for expression in [subregion, "$call($view)", "through($call, $view)"] {
            let read = if nullable {
                "if ($snapshot != null) { echo $snapshot[0]; } if ($view != null) { echo $view[0]; }"
            } else {
                "echo $snapshot[0]; echo $view[0];"
            };
            let source = format!(
                r#"
function through(function({ty}): {ty} $call, {ty} $value): {ty} {{ return $call($value); }}
function main(): void {{
    writable Bytes $first = Bytes::allocate(1);
    writable Bytes $second = Bytes::allocate(1);
    let $call = fn({ty} $value) => $value;
    writable {ty} $view = $first->getRegion(0, 1);
    let $snapshot = {expression};
    $view = $second->getRegion(0, 1);
    {read}
}}
"#
            );
            let mut program = lower(&source);
            doriac::mir_validation::validate_program(&program).unwrap();
            let function = main(&mut program);
            let view = local(function, "view");
            let snapshot = local(function, "snapshot");
            let first = local(function, "first");
            insert_after_assignment(
                function,
                snapshot,
                vec![Statement::EndBorrow { local: view }, byte_write(first)],
            );
            reject(&program, "retains it");
        }
    }
}

#[test]
fn explicit_readonly_region_capture_still_borrows_its_descriptor() {
    let mut program = lower(
        r#"
function main(): void {
    let $bytes = Bytes::allocate(1);
    writable ByteRegion $view = $bytes->getRegion(0, 1);
    let $call = fn() with ($view) => $view[0];
    echo $call();
}
"#,
    );
    let function = main(&mut program);
    let view = local(function, "view");
    let call = local(function, "call");
    let replacement = function.blocks.iter().flat_map(|block| &block.statements).find(|statement| matches!(statement, Statement::AssignLocal { target, .. } if *target == view)).unwrap().clone();
    insert_after_assignment(function, call, vec![replacement]);
    reject(&program, "parent is accessed while its reborrow is live");
}

#[test]
fn readonly_callback_snapshots_preserve_the_writable_ancestor_loan() {
    let mut program = lower(
        r#"
function main(): void {
    writable Bytes $bytes = Bytes::allocate(1);
    writable WritableByteRegion $parent = $bytes->getWritableRegion(0, 1);
    let $child = $parent->getRegion(0, 1);
    let $call = fn(ByteRegion $value) => $value;
    let $snapshot = $call($child);
    echo $snapshot[0];
}
"#,
    );
    let function = main(&mut program);
    let parent = local(function, "parent");
    let child = local(function, "child");
    let snapshot = local(function, "snapshot");
    insert_after_assignment(
        function,
        snapshot,
        vec![
            Statement::EndBorrow { local: child },
            Statement::AssignRegionIndex {
                region: parent,
                index: integer(IntegerType::Int64, 0),
                value: integer(IntegerType::UInt8, 9),
                index_span: doriac::source::Span::new(0, 0),
            },
        ],
    );
    reject(&program, "parent is accessed while its reborrow is live");
}

#[test]
fn readonly_region_copy_keeps_its_own_loan_after_original_carrier_ends() {
    let mut program = copy_fixture();
    let function = main(&mut program);
    let view = local(function, "view");
    let copy = local(function, "copy");
    insert_after_assignment(function, copy, vec![Statement::EndBorrow { local: view }]);
    doriac::mir_validation::validate_program(&program)
        .expect("ending original carrier must not invalidate its readonly copy");
    let function = main(&mut program);
    let bytes = local(function, "bytes");
    insert_after_assignment(
        function,
        copy,
        vec![Statement::EndBorrow { local: view }, byte_write(bytes)],
    );
    reject(&program, "retains it");
}

#[test]
fn region_carrier_cannot_be_read_after_end_borrow() {
    let mut program = copy_fixture();
    let function = main(&mut program);
    let copy = local(function, "copy");
    insert_after_assignment(function, copy, vec![Statement::EndBorrow { local: copy }]);
    reject(&program, "after its source ownership ended");
}

#[test]
fn resource_reads_follow_nested_transfer_order() {
    for (ty, setup) in [
        ("Bytes", "let $value = Bytes::allocate(2);"),
        (
            "WritableByteRegion",
            "writable Bytes $bytes = Bytes::allocate(2); let writable $value = $bytes->getWritableRegion(0, 2);",
        ),
    ] {
        let original = lower(&format!(
            "function consume(take {ty} $value): int {{ return $value->length; }}\n\
             function main(): void {{ {setup} let $result = consume($value); echo $result; }}"
        ));
        doriac::mir_validation::validate_program(&original)
            .unwrap_or_else(|error| panic!("{ty} baseline: {error:?}"));
        for consume_first in [false, true] {
            let mut program = original.clone();
            let function = main(&mut program);
            let result = local(function, "result");
            let span = function.source_span;
            let expression = function
                .blocks
                .iter_mut()
                .flat_map(|block| &mut block.statements)
                .find_map(|statement| match statement {
                    Statement::AssignLocal {
                        target,
                        value: Rvalue::Value(mir::ValueExpression::Integer(expression)),
                    } if *target == result => Some(expression),
                    _ => None,
                })
                .expect("fixture must retain the nested consuming call");
            let call = expression.clone();
            let mir::IntegerExpression::Call { args, .. } = &call else {
                panic!("{ty}: consuming call was materialized separately");
            };
            let value = args[0]
                .direct_place_local()
                .expect("consume must transfer its materialized argument owner");
            let operand = if ty == "Bytes" {
                mir::Operand::CollectionLength(value)
            } else {
                mir::Operand::RegionLength(value)
            };
            let read = mir::IntegerExpression::Use {
                ty: IntegerType::Int64,
                operand,
            };
            let (left, right) = if consume_first {
                (call, read)
            } else {
                (read, call)
            };
            *expression = mir::IntegerExpression::Binary {
                ty: IntegerType::Int64,
                op: mir::IntegerBinaryOp::Add,
                left: Box::new(left),
                right: Box::new(right),
                span,
                right_span: span,
            };
            if consume_first {
                reject(&program, "after its source ownership ended");
            } else {
                doriac::mir_validation::validate_program(&program)
                    .unwrap_or_else(|error| panic!("{ty} before transfer: {error:?}"));
            }
        }
    }
}

#[test]
fn temporary_region_loans_follow_nested_call_lifetimes() {
    let original = lower(
        r#"
function consume(take WritableByteRegion $view): int { return $view->length; }
function consumeWithByte(take WritableByteRegion $view, uint8 $byte): int { return $view->length; }
function getView(writable Bytes $bytes): WritableByteRegion { return $bytes->getWritableRegion(0, 2); }
function evaluate(writable Bytes $bytes): int { return $bytes->length; }
function main(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    let $consumed = consume(getView($bytes));
    let $withByte = consumeWithByte(getView($bytes), UInt8::from(1));
    let $length = evaluate($bytes);
}
"#,
    );
    let consume = original
        .functions
        .iter()
        .find(|function| function.name == "consume")
        .unwrap()
        .id;
    let consume_with_byte = original
        .functions
        .iter()
        .find(|function| function.name == "consumeWithByte")
        .unwrap()
        .id;
    let helper = original
        .functions
        .iter()
        .find(|function| function.name == "getView")
        .unwrap();
    for use_helper in [false, true] {
        for overlapping_read in [false, true] {
            let mut program = original.clone();
            let function = program
                .functions
                .iter_mut()
                .find(|function| function.name == "evaluate")
                .unwrap();
            let bytes = function.params[0];
            let Type::Collection(collection) = function.locals[bytes.0].ty else {
                panic!("fixture parameter must be Bytes");
            };
            let span = function.source_span;
            let source = Rvalue::Collection(mir::CollectionExpression::Local {
                collection,
                local: bytes,
                transfer: false,
                assume_non_null: false,
            });
            let region = if use_helper {
                Rvalue::Region(mir::RegionExpression::Call {
                    kind: mir::RegionType::bytes(ByteRegionKind::Writable),
                    function: helper.id,
                    args: vec![source],
                    span,
                    return_borrow: helper.return_borrow,
                })
            } else {
                Rvalue::Region(mir::RegionExpression::Region {
                    kind: mir::RegionType::bytes(ByteRegionKind::Writable),
                    source: Box::new(source),
                    offset: Box::new(integer(IntegerType::Int64, 0)),
                    length: Box::new(integer(IntegerType::Int64, 2)),
                    span,
                })
            };
            let call = if overlapping_read {
                mir::IntegerExpression::Call {
                    ty: IntegerType::Int64,
                    function: consume_with_byte,
                    args: vec![
                        region,
                        Rvalue::Value(mir::ValueExpression::Integer(mir::IntegerExpression::Use {
                            ty: IntegerType::UInt8,
                            operand: mir::Operand::CollectionIndex {
                                collection: bytes,
                                index: Box::new(integer(IntegerType::Int64, 0)),
                                positional: true,
                                index_span: span,
                                remove: false,
                            },
                        })),
                    ],
                    span,
                }
            } else {
                let call = mir::IntegerExpression::Call {
                    ty: IntegerType::Int64,
                    function: consume,
                    args: vec![region],
                    span,
                };
                mir::IntegerExpression::Binary {
                    ty: IntegerType::Int64,
                    op: mir::IntegerBinaryOp::Add,
                    left: Box::new(call.clone()),
                    right: Box::new(call),
                    span,
                    right_span: span,
                }
            };
            let terminator = function
                .blocks
                .iter_mut()
                .find_map(|block| {
                    matches!(block.terminator, mir::Terminator::Return(_))
                        .then_some(&mut block.terminator)
                })
                .expect("fixture must have a return expression");
            *terminator =
                mir::Terminator::Return(Rvalue::Value(mir::ValueExpression::Integer(call)));
            if overlapping_read {
                reject(
                    &program,
                    "temporary value retains conflicting source access",
                );
            } else {
                doriac::mir_validation::validate_program(&program).unwrap_or_else(|error| {
                    panic!("sequential reuse (helper={use_helper}): {error:?}")
                });
            }
        }
    }
}

#[test]
fn grouped_region_alias_retains_storage_after_its_sibling_ends() {
    let mut program = lower(
        r#"
function main(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    {
        ByteRegion $left, $right = $bytes->getRegion(0, 2);
        let $used = $right[0];
    }
    $bytes[0] = 7;
}
"#,
    );
    let function = main(&mut program);
    let left = local(function, "left");
    let right = local(function, "right");
    let bytes = local(function, "bytes");
    let (block, index) = function
        .blocks
        .iter_mut()
        .find_map(|block| {
            block
                .statements
                .iter()
                .position(|statement| {
                    matches!(statement, Statement::AssignLocalGroup { targets, .. }
                        if targets.as_slice() == [left, right])
                })
                .map(|index| (block, index))
        })
        .expect("fixture must lower to one grouped descriptor assignment");
    block
        .statements
        .insert(index + 1, Statement::EndBorrow { local: left });
    doriac::mir_validation::validate_program(&program)
        .expect("ending one grouped descriptor must leave its sibling usable");

    let function = main(&mut program);
    let block = function
        .blocks
        .iter_mut()
        .find(|block| {
            block.statements.iter().any(|statement| {
                matches!(statement, Statement::AssignLocalGroup { targets, .. }
                    if targets.contains(&right))
            })
        })
        .unwrap();
    let index = block
        .statements
        .iter()
        .position(|statement| matches!(statement, Statement::EndBorrow { local } if *local == left))
        .unwrap();
    block.statements.insert(index + 1, byte_write(bytes));
    reject(&program, "retains it");
}

#[test]
fn missing_copy_region_scope_end_keeps_the_source_frozen() {
    let mut program = copy_fixture();
    let function = main(&mut program);
    let copy = local(function, "copy");
    for block in &mut function.blocks {
        block.statements.retain(
            |statement| !matches!(statement, Statement::EndBorrow { local } if *local == copy),
        );
    }
    doriac::mir_validation::validate_program(&program)
        .expect("dead region copies do not require lexical EndBorrow to release their loans");
    let function = main(&mut program);
    let bytes = local(function, "bytes");
    let used = local(function, "used");
    let block = function.blocks.iter_mut().find(|block| block.statements.iter().any(|statement| {
        matches!(statement, Statement::AssignCollectionIndex { collection, .. } if *collection == bytes)
    })).unwrap();
    let index = block.statements.iter().position(|statement| {
        matches!(statement, Statement::AssignCollectionIndex { collection, .. } if *collection == bytes)
    }).unwrap();
    // The missing EndBorrow is only unsafe when the alias really remains live.
    block.statements.insert(
        index + 1,
        Statement::AssignLocal {
            target: used,
            value: Rvalue::Value(mir::ValueExpression::Integer(mir::IntegerExpression::Use {
                ty: IntegerType::UInt8,
                operand: mir::Operand::RegionIndex {
                    region: copy,
                    index: Box::new(integer(IntegerType::Int64, 0)),
                    index_span: doriac::source::Span::new(0, 0),
                },
            })),
        },
    );
    reject(&program, "retains it");
}

#[test]
fn writable_region_cannot_be_forged_from_readonly_storage_access() {
    let mut program = writable_fixture();
    let function = main(&mut program);
    let bytes = local(function, "bytes");
    function.locals[bytes.0].writable = false;
    reject(&program, "readonly source binding");
}

#[test]
fn writable_region_excludes_source_reads_and_mutation() {
    for write in [false, true] {
        let mut program = writable_fixture();
        let function = main(&mut program);
        let bytes = local(function, "bytes");
        let view = local(function, "view");
        let statement = if write {
            byte_write(bytes)
        } else {
            let target = mir::LocalId(function.locals.len());
            function.locals.push(mir::Local {
                id: target,
                name: "forged_read".into(),
                ty: Type::Scalar(mir::ScalarType::Integer(IntegerType::Int64)),
                writable: false,
                owned: false,
                synthetic: true,
                binding: None,
            });
            Statement::AssignLocal {
                target,
                value: Rvalue::Value(mir::ValueExpression::Integer(mir::IntegerExpression::Use {
                    ty: IntegerType::Int64,
                    operand: mir::Operand::CollectionLength(bytes),
                })),
            }
        };
        insert_after_assignment(function, view, vec![statement]);
        reject(&program, "retains it");
    }
}

#[test]
fn writable_region_descriptor_cannot_be_duplicated_as_a_copy() {
    let mut program = lower(
        r#"
function main(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    {
        let $view = $bytes->getWritableRegion(0, 2);
        let writable $moved = $view;
        $moved[0] = 1;
    }
}
"#,
    );
    let function = main(&mut program);
    let moved = local(function, "moved");
    let assignment = function.blocks.iter_mut().flat_map(|block| &mut block.statements)
        .find(|statement| matches!(statement, Statement::AssignLocal { target, .. } if *target == moved)).unwrap();
    let Statement::AssignLocal {
        value: Rvalue::Region(mir::RegionExpression::Local { transfer, .. }),
        ..
    } = assignment
    else {
        panic!("move fixture must transport the region descriptor directly");
    };
    assert!(*transfer);
    *transfer = false;
    reject(&program, "inconsistent descriptor ownership");
}

#[test]
fn live_subregion_suspends_parent_but_child_end_releases_it() {
    let mut program = lower(
        r#"
function main(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    {
        writable WritableByteRegion $view = $bytes->getWritableRegion(0, 2);
        {
            writable WritableByteRegion $child = $view->getWritableRegion(0, 1);
            $child[0] = 3;
        }
        $view[0] = 4;
    }
    $bytes[0] = 7;
}
"#,
    );
    let function = main(&mut program);
    let view = local(function, "view");
    let child = local(function, "child");
    insert_after_assignment(
        function,
        child,
        vec![Statement::AssignRegionIndex {
            region: view,
            index: integer(IntegerType::Int64, 0),
            value: integer(IntegerType::UInt8, 5),
            index_span: doriac::source::Span::new(0, 0),
        }],
    );
    reject(&program, "parent is accessed while its reborrow is live");
}

#[test]
fn helper_return_cannot_erase_its_retained_source_contract() {
    let original = lower(
        r#"
function window(Bytes $bytes): ByteRegion { return $bytes->getRegion(0, 1); }
function main(): void {
    let $bytes = Bytes::allocate(2);
    let $view = window($bytes);
    let $used = $view[0];
}
"#,
    );
    let mut program = original;
    let function = program
        .functions
        .iter_mut()
        .find(|function| function.name == "window")
        .unwrap();
    for statement in function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
    {
        if let Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) = statement {
            plan.returns.clear();
        }
    }
    reject(&program, "loses its retained source plan");
}

#[test]
fn readonly_region_carrier_cannot_claim_move_ownership() {
    let mut program = copy_fixture();
    let function = main(&mut program);
    let copy = local(function, "copy");
    assert_eq!(
        function.locals[copy.0].ty,
        Type::Region(doriac::mir::RegionType {
            access: ByteRegionKind::Readonly,
            array: None
        })
    );
    function.locals[copy.0].owned = true;
    reject(&program, "Copy byte region cannot own a descriptor");
}

#[test]
fn callable_region_return_cannot_erase_its_retained_parameter_contract() {
    let mut program = lower(
        r#"
function apply(function(ByteRegion): ByteRegion $call, ByteRegion $view): ByteRegion {
    return $call($view);
}
function main(): void {
    let $bytes = Bytes::allocate(1);
    let $forward = fn(ByteRegion $view) => $view;
    let $result = apply($forward, $bytes->getRegion(0, 1));
    let $used = $result[0];
}
"#,
    );
    let mut erased = 0;
    for signature in &mut program.function_types {
        if signature.return_type
            == mir::ReturnType::Value(Type::Region(doriac::mir::RegionType {
                access: ByteRegionKind::Readonly,
                array: None,
            }))
        {
            assert_eq!(
                signature.return_borrow.unwrap().kind,
                mir::ReturnBorrowKind::Retained
            );
            signature.return_borrow = None;
            erased += 1;
        }
    }
    assert!(
        erased > 0,
        "fixture must include a structural region return contract"
    );
    // Structural validation precedes executable-origin solving, so the known
    // closure cannot disguise disagreement with its original descriptor.
    reject(&program, "disagrees with its descriptor or structural type");

    // An opaque callback has no descriptor to supply its missing contract.
    // Independently check that erasing the bound still loses the region loan.
    let mut opaque = lower(
        r#"
function apply(function(ByteRegion): ByteRegion $call, ByteRegion $view): ByteRegion {
    return $call($view);
}
function main(): void {
    // An `int` result keeps this function value's own type out of the
    // region signatures the test erases.
    let $reach = function(function(ByteRegion): ByteRegion $call, ByteRegion $view): int {
        return apply($call, $view)->length;
    };
}
"#,
    );
    for signature in &mut opaque.function_types {
        if signature.return_type
            == mir::ReturnType::Value(Type::Region(doriac::mir::RegionType {
                access: ByteRegionKind::Readonly,
                array: None,
            }))
        {
            signature.return_borrow = None;
        }
    }
    reject(
        &opaque,
        "byte region return has no retained source provenance",
    );
}

#[test]
fn consuming_receiver_cannot_be_forged_as_any_retained_return_source() {
    for (result, body) in [
        ("ByteRegion", "return $source->getRegion(0, 1);"),
        ("?ByteRegion", "return $source->getRegion(0, 1);"),
        (
            "function(): int",
            "let $view = $source->getRegion(0, 1); return fn() with (take $view) => $view->length;",
        ),
    ] {
        let original = lower(&format!(
            "class Packet {{ consuming function finish(Bytes $source): {result} {{ {body} }} }} function main(): void {{ let $source = Bytes::allocate(1); let $packet = new Packet(); let $finished = $packet->finish($source); }}"
        ));
        for inherited in [false, true] {
            let mut program = original.clone();
            let function = program
                .functions
                .iter_mut()
                .find(|function| {
                    function
                        .method
                        .as_ref()
                        .is_some_and(|method| method.name == "finish")
                })
                .expect("fixture must include the consuming method");
            assert_eq!(function.receiver_mode, Some(mir::ReceiverMode::Consuming));
            let receiver = function.params[0];
            assert!(function.locals[receiver.0].owned);
            // A missing single-source header must not let a forged complete
            // retained plan name a source destroyed by this consuming call.
            function.return_borrow = None;
            let plan = function.blocks[function.entry_block.0]
                .statements
                .iter_mut()
                .find_map(|statement| match statement {
                    Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => {
                        Some(plan)
                    }
                    _ => None,
                })
                .expect("the caller argument must carry a retained return plan");
            assert!(!plan.returns.is_empty());
            plan.returns = vec![mir::RetainedSource {
                local: receiver,
                inherited,
                writable: false,
                lifetime: doriac::types::RetainedLifetime::LastUse,
                owned_path: Vec::new(),
            }];
            reject(
                &program,
                "retained return cannot borrow from a consuming receiver",
            );
        }
    }
}

/// Decision 0134: a caller through a region requirement holds the receiver
/// loan whichever implementation runs, so an interface entry and a generic
/// instance must state it even when their implementation returns no region.
#[test]
fn region_requirement_plans_state_the_contract_for_independent_implementations() {
    let program = doriac::lower_source_to_mir(
        "region-requirement-plans.doria",
        r#"
use Doria\Std\Io\ByteRegion;
interface Viewing { function view(): ?ByteRegion; }
class Absent implements Viewing { function view(): ?ByteRegion { return null; } }
function erased(Viewing $viewing): ?ByteRegion { return $viewing->view(); }
function constrained<T implements Viewing>(T $value): ?ByteRegion { return $value->view(); }
function main(): void {
    let $absent = new Absent();
    echo erased($absent) == null;
    echo constrained($absent) == null;
}
"#,
    )
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    for is_target in [
        |name: &str| name.contains("<interface-entry#"),
        |name: &str| name.contains("constrained"),
    ] {
        let mut missing = program.clone();
        let function = missing
            .functions
            .iter_mut()
            .find(|function| is_target(&function.name))
            .expect("program should contain this function");
        for statement in &mut function.blocks[0].statements {
            if let Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) =
                statement
            {
                plan.returns.clear();
            }
        }
        let error = doriac::mir_validation::validate_program(&missing)
            .expect_err("a plan without its region contract must be rejected");
        assert!(
            error
                .message
                .contains("byte region return signature loses its retained source plan"),
            "{error:?}"
        );
    }
}

const REGION_OWNERS: &str = r#"
class View { function __construct(ArrayRegion<int> $items) {} }
class Editor { function __construct(take writable WritableArrayRegion<int> $items) {} }
class Child { ArrayRegion<int> $items; function __construct(parameter ArrayRegion<int> $source) { $this->items = $source; } }
function first(View $view): ArrayRegion<int> { return $view->items; }
function main(): void {
    writable int[] $numbers = [1, 2];
    { let $view = new View($numbers->getRegion(0, 2)); echo $view->items[0]; echo first($view)[1]; }
    $numbers[0] = 3;
    { let $child = new Child($numbers->getRegion(0, 1)); echo $child->items[0]; }
    {
        let writable $editor = new Editor($numbers->getWritableRegion(0, 2));
        $editor->items[0] = 4;
    }
    echo $numbers[0];
}
"#;

fn named<'a>(program: &'a mut mir::Program, name: &str) -> &'a mut mir::Function {
    program
        .functions
        .iter_mut()
        .find(|function| function.name == name)
        .unwrap()
}

fn retained_plan(function: &mut mir::Function) -> &mut mir::RetainedSourcesPlan {
    function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::ControlFlowPlan(mir::ControlFlowPlan::RetainedSources(plan)) => Some(plan),
            _ => None,
        })
        .unwrap()
}

/// The first local that `matches` accepts the assigned value of.
fn assigned(
    function: &mut mir::Function,
    matches: impl Fn(&Rvalue) -> bool,
) -> (mir::LocalId, &mut Rvalue) {
    function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            Statement::AssignLocal { target, value } if matches(value) => Some((*target, value)),
            _ => None,
        })
        .unwrap()
}

fn array_write(collection: mir::LocalId) -> Statement {
    Statement::AssignCollectionIndex {
        collection,
        positional: true,
        index: integer(IntegerType::Int64, 0),
        value: integer(IntegerType::Int64, 7),
        index_span: doriac::source::Span::new(0, 0),
    }
}

#[test]
fn a_region_property_keeps_its_source_in_use_while_the_object_lives() {
    // The write comes after the object's last use. Destroying the object can
    // still read the region.
    for owner in ["view", "child", "editor"] {
        let mut program = lower(REGION_OWNERS);
        let function = main(&mut program);
        let numbers = local(function, "numbers");
        let owner = local(function, owner);
        let (block, index) = function
            .blocks
            .iter()
            .enumerate()
            .find_map(|(block, contents)| {
                let index = contents.statements.iter().position(|statement| {
                    matches!(statement, Statement::DropClass { local, .. } if *local == owner)
                })?;
                Some((block, index))
            })
            .unwrap();
        function.blocks[block]
            .statements
            .insert(index, array_write(numbers));
        reject(
            &program,
            "is mutated or ended while a live value retains it",
        );
    }
}

#[test]
fn a_constructor_cannot_hide_or_shorten_the_region_it_keeps() {
    for constructor in [
        "View::__construct",
        "Child::__construct",
        "Editor::__construct",
    ] {
        let mut erased = lower(REGION_OWNERS);
        retained_plan(named(&mut erased, constructor))
            .constructs
            .clear();
        reject(&erased, "retained source");

        let mut shortened = lower(REGION_OWNERS);
        for source in &mut retained_plan(named(&mut shortened, constructor)).constructs {
            source.lifetime = mir::RetainedLifetime::LastUse;
        }
        reject(&shortened, "inherit an input's loans until cleanup");
    }
    // The caller still owns a writable region it only lends.
    let mut lent = lower(REGION_OWNERS);
    let constructor = named(&mut lent, "Editor::__construct");
    let parameter = constructor.params[1];
    constructor.locals[parameter.0].owned = false;
    reject(&lent, "inherit an input's loans until cleanup");
}

#[test]
fn a_function_cannot_return_a_region_property_without_its_owner() {
    let mut program = lower(REGION_OWNERS);
    retained_plan(named(&mut program, "first")).returns.clear();
    reject(&program, "retained source");
}

#[test]
fn a_region_property_read_keeps_its_type_access_and_owner() {
    let region = |value: &Rvalue| {
        matches!(
            value,
            Rvalue::Region(mir::RegionExpression::Property { kind, .. }) if kind.is_writable()
        )
    };
    let mut readonly = lower(REGION_OWNERS);
    for class in &mut readonly.classes {
        if class.name == "Editor" {
            for property in &mut class.properties {
                property.writable = false;
            }
        }
    }
    reject(&readonly, "readonly property");

    let mut receiver = lower(REGION_OWNERS);
    let function = main(&mut receiver);
    let editor = local(function, "editor");
    function.locals[editor.0].writable = false;
    reject(&receiver, "readonly property");

    let mut owned = lower(REGION_OWNERS);
    let function = main(&mut owned);
    let (target, _) = assigned(function, region);
    function.locals[target.0].owned = true;
    reject(&owned, "ownership");

    let mut retyped = lower(REGION_OWNERS);
    let function = main(&mut retyped);
    let (target, value) = assigned(function, region);
    let Rvalue::Region(mir::RegionExpression::Property { kind, .. }) = value else {
        unreachable!()
    };
    kind.access = ByteRegionKind::Readonly;
    let readonly = Type::Region(*kind);
    function.locals[target.0].ty = readonly;
    function.locals[target.0].writable = false;
    reject(&retyped, "property");
}

/// Language checking refuses a change to storage that a returned enum still
/// views. Validation must find the same by itself.
#[test]
fn a_returned_enum_holding_a_region_keeps_its_loan() {
    for value in [
        "own(Slice::Some($bytes->getRegion(0, 1)))",
        "same(own(Slice::Some($bytes->getRegion(0, 1))))",
        "new Page(Slice::Some($bytes->getRegion(0, 1)))->slice()",
    ] {
        let mut program = lower(&format!(
            r#"
enum Slice {{ case Some(ByteRegion $view); case None; }}
class Page
{{
    function __construct(Slice $kept) {{}}
    function slice(): Slice {{ return $this->kept; }}
}}
function own(take Slice $slice): Slice {{ return $slice; }}
function same<T>(take T $value): T {{ return $value; }}
function first(Slice $slice): uint8
{{
    return match ($slice) {{ Slice::Some($view) => $view[0], Slice::None => 0, }};
}}
function main(): void
{{
    writable Bytes $bytes = Bytes::allocate(1);
    let $kept = {value};
    echo first($kept);
    $bytes[0] = 9;
}}
"#
        ));
        doriac::mir_validation::validate_program(&program).unwrap();
        let function = main(&mut program);
        let bytes = local(function, "bytes");
        let kept = local(function, "kept");
        insert_after_assignment(function, kept, vec![byte_write(bytes)]);
        reject(&program, "retains it");
    }
}
