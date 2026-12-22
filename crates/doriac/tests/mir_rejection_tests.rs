//! MIR that lowering never produces, and the proof that rejects it.
//!
//! Each case applies one kind of change to every matching place of a valid
//! program. At least one result must be rejected with the message of the
//! proof the case is about, and the validator must return an answer for all
//! of them.

use doriac::mir::Program;
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
enum Change {
    /// Remove the statement.
    Remove,
    /// Move the statement to every other position of the function.
    Move,
    /// Replace the local with each other one.
    OtherLocal,
    /// Replace the value.
    Set(&'static str),
}

/// A change to an example's functions of one name, or to its tables.
struct Case {
    example: &'static str,
    function: Option<&'static str>,
    /// The places to change, where `*` is every index.
    place: &'static str,
    change: Change,
    message: &'static str,
}

fn places(value: &Value, pattern: &[&str], at: String, found: &mut Vec<String>) {
    let Some((step, rest)) = pattern.split_first() else {
        found.push(at);
        return;
    };
    if *step == "*" {
        for (index, item) in value.as_array().into_iter().flatten().enumerate() {
            places(item, rest, format!("{at}/{index}"), found);
        }
    } else if let Some(item) = value.pointer(&format!("/{step}")) {
        places(item, rest, format!("{at}/{step}"), found);
    }
}

/// `function` without the statement `place` is in, and that statement.
fn without_statement(function: &Value, place: &str) -> (Value, Value) {
    let steps = place.split('/').collect::<Vec<_>>();
    let statements = steps[..4].join("/");
    let mut rest = function.clone();
    let statement = rest
        .pointer_mut(&statements)
        .and_then(Value::as_array_mut)
        .unwrap()
        .remove(steps[4].parse().unwrap());
    (rest, statement)
}

/// Every version of `value` that differs by one `change` at `place`.
fn variants(value: &Value, place: &str, change: Change) -> Vec<Value> {
    let pattern = place.split('/').skip(1).collect::<Vec<_>>();
    let mut found = Vec::new();
    places(value, &pattern, String::new(), &mut found);
    let mut variants = Vec::new();
    for place in found {
        let mut replace = |new: Value| {
            let mut variant = value.clone();
            *variant.pointer_mut(&place).unwrap() = new;
            variants.push(variant);
        };
        match change {
            Change::Set(new) => replace(serde_json::from_str(new).unwrap()),
            Change::OtherLocal => {
                for local in 0..value["locals"].as_array().unwrap().len() {
                    replace(local.into());
                }
            }
            Change::Remove => variants.push(without_statement(value, &place).0),
            Change::Move => {
                let (rest, statement) = without_statement(value, &place);
                for block in 0..rest["blocks"].as_array().unwrap().len() {
                    let statements = format!("/blocks/{block}/statements");
                    let length = rest.pointer(&statements).unwrap().as_array().unwrap().len();
                    for position in 0..=length {
                        let mut variant = rest.clone();
                        variant
                            .pointer_mut(&statements)
                            .and_then(Value::as_array_mut)
                            .unwrap()
                            .insert(position, statement.clone());
                        variants.push(variant);
                    }
                }
            }
        }
    }
    variants.retain(|variant| variant != value);
    variants
}

fn check(case: &Case) {
    let path = format!(
        "{}/../../examples/native/{}.doria",
        env!("CARGO_MANIFEST_DIR"),
        case.example
    );
    let source = std::fs::read_to_string(path).unwrap();
    let program = doriac::lower_source_to_mir("rejected.doria", &source).unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    let mut answers = BTreeSet::new();
    let mut answer = |mutant: Program| {
        let answer = doriac::mir_validation::validate_program(&mutant);
        answers.insert(answer.map_or_else(|error| error.message, |()| "accepted".to_string()));
    };
    if let Some(name) = case.function {
        for (index, function) in program.functions.iter().enumerate() {
            if function.name != name {
                continue;
            }
            let function = serde_json::to_value(function).unwrap();
            for variant in variants(&function, case.place, case.change) {
                let mut mutant = program.clone();
                mutant.functions[index] = serde_json::from_value(variant).unwrap();
                answer(mutant);
            }
        }
    } else {
        let tables = serde_json::to_value(&program).unwrap();
        for variant in variants(&tables, case.place, case.change) {
            answer(serde_json::from_value(variant).unwrap());
        }
    }
    assert!(
        answers.iter().any(|answer| answer.contains(case.message)),
        "{} at {}: expected `{}`, found {answers:#?}",
        case.example,
        case.place,
        case.message
    );
}

fn check_all(cases: &[Case]) {
    for case in cases {
        check(case);
    }
}

#[test]
fn a_view_cannot_outlive_or_conflict_with_its_source() {
    check_all(&[
        Case {
            example: "main_byte_region_reuse",
            function: Some("main"),
            place: "/blocks/*/statements/*/AssignRegionIndex/value/Value/Integer/Binary/left/Use/operand/RegionIndex/region",
            change: Change::OtherLocal,
            message: "byte region parent is accessed while its reborrow is live",
        },
        Case {
            example: "main_read_transfer_plan",
            function: Some("configure"),
            place: "/blocks/*/statements/*/ControlFlowPlan/RetainedSources/returns/*/inherited",
            change: Change::Set("false"),
            message: "iterator retains an ended source owner",
        },
        Case {
            example: "main_stage25a_writable_weak_reference",
            function: Some("main"),
            place: "/blocks/*/statements/*/AssignLocal",
            change: Change::Move,
            message: "property view is used after its source ownership ended",
        },
        Case {
            example: "main_stage23_collection_oob_panic",
            function: Some("main"),
            place: "/blocks/*/statements/*/DropCollection",
            change: Change::Move,
            message: "resource view is used after its source ownership ended",
        },
        Case {
            example: "main_byte_region_nullable",
            function: Some("apply"),
            place: "/blocks/*/terminator/CheckedIndirectCall/result",
            change: Change::OtherLocal,
            message: "is used after its source ownership ended",
        },
        Case {
            example: "main_array_region_element_bounds_panic",
            function: Some("main"),
            place: "/blocks/*/statements/*/DropCollection",
            change: Change::Move,
            message: "is mutated or ended while a live value retains it",
        },
    ]);
}

#[test]
fn a_function_declares_the_storage_it_returns() {
    check_all(&[
        Case {
            example: "main_consuming_retained_receiver",
            function: Some("forward"),
            place: "/blocks/*/statements/*/AssignLocal/value/Class/Local/local",
            change: Change::OtherLocal,
            message: "returned storage disagrees with executable ownership provenance",
        },
        Case {
            example: "main_write_transfer_plan",
            function: Some("Doria\\Std\\Io\\ReadinessSet::register"),
            place: "/blocks/*/statements/*/ControlFlowPlan/RetainedSources/returned_selectors/*/Member/origin/start",
            change: Change::Set("0"),
            message: "returned ownership selectors disagree with executable storage provenance",
        },
        Case {
            example: "main_readiness_membership",
            function: Some("Doria\\Std\\Io\\ReadinessSet::register"),
            place: "/blocks/*/statements/*/ControlFlowPlan/RetainedSources/stores",
            change: Change::Set("[]"),
            message: "stored owner loses or outlives a retained input source",
        },
        Case {
            example: "main_readiness_membership",
            function: Some("Doria\\Std\\Io\\ReadinessSet::unregister"),
            place: "/blocks/*/statements/*/ControlFlowPlan/RetainedSources/removals",
            change: Change::Set("[]"),
            message: "removed storage disagrees with executable ownership effects",
        },
        Case {
            example: "main_stage35_interface_shared_access",
            function: Some("change"),
            place: "/params/*",
            change: Change::OtherLocal,
            message: "writable replacement lacks proven storage origins",
        },
        Case {
            example: "main_stage35_interface_exact_self",
            function: Some("Factory::duplicate::<interface-entry#2>"),
            place: "/blocks/*/statements/*/AssignLocal",
            change: Change::Remove,
            message: "does not prove exact dynamic class#",
        },
    ]);
}

#[test]
fn a_borrowed_value_has_a_source_other_than_itself() {
    check_all(&[Case {
        example: "main_nullable_returned_closures",
        function: Some("forward"),
        place: "/blocks/*/statements/*/AssignLocal/value/NullableFunction/Local/local",
        change: Change::OtherLocal,
        message: "function-value local4 has a recursive assignment",
    }]);
}

#[test]
fn a_stack_closure_stays_in_the_function_that_creates_it() {
    check_all(&[Case {
        example: "main_stage35a_transferred_closure",
        function: None,
        place: "/closure_descriptors/*/environment_placement",
        change: Change::Set("\"Stack\""),
        message: "stack closure environment escapes its owning activation",
    }]);
}

#[test]
fn malformed_tables_are_rejected_before_anything_reads_them() {
    check_all(&[
        Case {
            example: "main_stream_partial_write",
            function: None,
            place: "/enums/*/layout/align",
            change: Change::Set("5"),
            message: "layout cannot hold a value",
        },
        Case {
            example: "main_ffi_array_field_length_panic",
            function: None,
            place: "/foreign_aggregates/*/layout/align",
            change: Change::Set("5"),
            message: "layout cannot hold a value",
        },
        Case {
            example: "main_ffi_misaligned_pointer_panic",
            function: Some("address"),
            place: "/id",
            change: Change::Set("1000"),
            message: "function table slot",
        },
    ]);
}
