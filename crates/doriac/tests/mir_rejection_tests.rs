//! MIR that lowering never produces, and the proof that rejects it.
//!
//! Each case applies one kind of change to every matching place of a valid
//! program. At least one result must be rejected with the message of the
//! proof the case is about, and the validator must return an answer for all
//! of them.

use doriac::mir::Program;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
enum Change<'a> {
    /// Remove the statement.
    Remove,
    /// Add a copy after the list entry.
    Repeat,
    /// Move the statement to every other position of the function.
    Move,
    /// Replace the local with each other one.
    OtherLocal,
    /// Swap the list entry with the next one.
    Swap,
    /// Replace the number with each one that could name another entry.
    OtherNumber,
    /// Replace the value.
    Set(&'a str),
}

/// A change to an example's functions of one name, or to its tables.
struct Case<'a> {
    example: &'a str,
    function: Option<&'a str>,
    /// The places to change, where `*` is every index.
    place: &'a str,
    change: Change<'a>,
    /// The message, where `{}` is any text.
    message: &'a str,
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

/// The places in `value` that `pattern` names.
fn matching_places(value: &Value, pattern: &str) -> Vec<String> {
    let pattern = pattern.split('/').skip(1).collect::<Vec<_>>();
    let mut found = Vec::new();
    places(value, &pattern, String::new(), &mut found);
    found
}

/// Every version of `value` that differs by one `change` at `place`.
fn variants(value: &Value, place: &str, change: Change<'_>) -> Vec<Value> {
    let mut variants = Vec::new();
    let mut replace = |new: Value| {
        let mut variant = value.clone();
        *variant.pointer_mut(place).unwrap() = new;
        variants.push(variant);
    };
    let entry = || {
        let (list, index) = place.rsplit_once('/').unwrap();
        (list, index.parse::<usize>().unwrap())
    };
    match change {
        Change::Set(new) => replace(serde_json::from_str(new).unwrap()),
        Change::OtherLocal => {
            for local in 0..value["locals"].as_array().unwrap().len() {
                replace(local.into());
            }
        }
        Change::OtherNumber => {
            for number in (0..24).chain([1000]) {
                replace(number.into());
            }
        }
        Change::Repeat | Change::Swap => {
            let (list, index) = entry();
            let mut variant = value.clone();
            let list = variant
                .pointer_mut(list)
                .and_then(Value::as_array_mut)
                .unwrap();
            if matches!(change, Change::Repeat) {
                list.insert(index + 1, list[index].clone());
            } else if index + 1 < list.len() {
                list.swap(index, index + 1);
            }
            variants.push(variant);
        }
        Change::Remove => {
            let (list, index) = entry();
            let mut variant = value.clone();
            variant
                .pointer_mut(list)
                .and_then(Value::as_array_mut)
                .unwrap()
                .remove(index);
            variants.push(variant);
        }
        Change::Move => {
            let (rest, statement) = without_statement(value, place);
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
    variants.retain(|variant| variant != value);
    variants
}

/// The valid program of an example, of a test program under `fixtures/`, or
/// of a build plan there.
fn lowered(example: &str) -> Program {
    let directory = if example.starts_with("fixtures/") {
        "tests"
    } else {
        "../../examples/native"
    };
    let path = format!("{}/{directory}/{example}", env!("CARGO_MANIFEST_DIR"));
    let program = if example.ends_with(".json") {
        doriac::lower_build_plan_file_to_mir(path)
    } else {
        let source = std::fs::read_to_string(path + ".doria").unwrap();
        doriac::lower_source_to_mir("rejected.doria", &source)
    }
    .unwrap();
    doriac::mir_validation::validate_program(&program).unwrap();
    program
}

/// Whether `answer` contains `message`, where `{}` is any text.
fn says(answer: &str, message: &str) -> bool {
    let mut rest = answer;
    message.split("{}").all(|part| match rest.find(part) {
        Some(at) => {
            rest = &rest[at + part.len()..];
            true
        }
        None => false,
    })
}

/// Gives `seen` the validator's answer to each variant until it returns true.
fn answers(case: &Case<'_>, program: &Program, mut seen: impl FnMut(String) -> bool) -> bool {
    let mut answer = |mutant: Program| {
        let answer = doriac::mir_validation::validate_program(&mutant);
        seen(answer.map_or_else(|error| error.message, |()| "accepted".to_string()))
    };
    let Some(name) = case.function else {
        let tables = serde_json::to_value(program).unwrap();
        return matching_places(&tables, case.place).iter().any(|place| {
            variants(&tables, place, case.change)
                .into_iter()
                .filter_map(|variant| serde_json::from_value(variant).ok())
                .any(&mut answer)
        });
    };
    program
        .functions
        .iter()
        .enumerate()
        .any(|(index, function)| {
            if function.name != name {
                return false;
            }
            let function = serde_json::to_value(function).unwrap();
            matching_places(&function, case.place).iter().any(|place| {
                variants(&function, place, case.change)
                    .into_iter()
                    .filter_map(|variant| serde_json::from_value(variant).ok())
                    .any(|function| {
                        let mut mutant = program.clone();
                        mutant.functions[index] = function;
                        answer(mutant)
                    })
            })
        })
}

fn check(case: &Case<'_>) {
    let mut found = BTreeSet::new();
    answers(case, &lowered(case.example), |answer| {
        found.insert(answer);
        false
    });
    assert!(
        found.iter().any(|answer| says(answer, case.message)),
        "{} at {}: expected `{}`, found {found:#?}",
        case.example,
        case.place,
        case.message
    );
}

fn check_all(cases: &[Case<'_>]) {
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
            place: "/blocks/*/statements/*",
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

/// Changes one part of the retained-source contract `function` declares.
fn check_contract(
    example: &'static str,
    function: &'static str,
    changes: &[(&str, Change, &'static str)],
) {
    for (part, change, message) in changes {
        check(&Case {
            example,
            function: Some(function),
            place: &format!("/blocks/*/statements/*/ControlFlowPlan/RetainedSources{part}"),
            change: *change,
            message,
        });
    }
}

#[test]
fn a_contract_names_each_returned_owner_once() {
    check_contract(
        "main_read_transfer_plan",
        "Doria\\Std\\Io\\ReadinessSet::register",
        &[
            (
                "/returned_selectors/*",
                Change::Repeat,
                "returned ownership selector is duplicated",
            ),
            (
                "/returned_selectors",
                Change::Set(r#"[{"Input":0}]"#),
                "returned ownership selector must name an exact key input",
            ),
        ],
    );
    check_contract(
        "main_readiness_membership",
        "Doria\\Std\\Io\\ReadinessSet::unregister",
        &[(
            "/returned_selectors",
            Change::Set(r#"["All"]"#),
            "returned ownership selector requires a key result",
        )],
    );
}

#[test]
fn a_contract_stores_only_live_loans_in_a_writable_input() {
    check_contract(
        "main_read_transfer_plan",
        "Doria\\Std\\Io\\ReadinessSet::register",
        &[
            (
                "/stores/*",
                Change::Repeat,
                "stored source contract must name a unique writable borrowed input",
            ),
            (
                "/stores/*/destination",
                Change::OtherLocal,
                "stored source contract must name a unique writable borrowed input",
            ),
            (
                "/stores/*/sources",
                Change::Set(
                    r#"[{"local":2,"inherited":false,"writable":false,"lifetime":"Cleanup","owned_path":[]}]"#,
                ),
                "stored source contract must retain live input loans",
            ),
        ],
    );
}

#[test]
fn a_contract_removes_from_a_unique_writable_input() {
    check_contract(
        "main_readiness_membership",
        "Doria\\Std\\Io\\ReadinessSet::unregister",
        &[
            (
                "/removals/*",
                Change::Repeat,
                "storage removal must name a unique writable input",
            ),
            (
                "/removals/*/destination",
                Change::OtherLocal,
                "storage selection must name an input owner",
            ),
            (
                "/removals/*/selectors/*",
                Change::Repeat,
                "storage selection keys must be unique and ordered",
            ),
            (
                "/removals/*/selectors",
                Change::Set(r#"[{"Input":0}]"#),
                "storage selection must name a key input",
            ),
        ],
    );
}

#[test]
fn a_contract_describes_returned_storage_once() {
    check_contract(
        "main_readiness_membership",
        "Doria\\Std\\Io\\ReadinessSet::unregister",
        &[
            (
                "/returned_storage/selections/*",
                Change::Repeat,
                "returned storage selection is duplicated",
            ),
            (
                "/returned_storage/inputs",
                Change::Set("[1]"),
                "returned storage must name unique owning carrier inputs",
            ),
            (
                "/returned_storage/members",
                Change::Set(
                    r#"[
                        {"identity":{"origin":{"source":0,"start":0,"end":1,"expansion":0},"callers":[]},"path":[],"sources":[],"repeated":false},
                        {"identity":{"origin":{"source":0,"start":0,"end":1,"expansion":0},"callers":[]},"path":[],"sources":[],"repeated":false}
                    ]"#,
                ),
                "returned storage member is duplicated",
            ),
            (
                "/returned_storage/direct",
                Change::Set(
                    r#"[{"local":2,"inherited":false,"writable":false,"lifetime":"Cleanup","owned_path":[]}]"#,
                ),
                "returned storage must retain live input loans",
            ),
        ],
    );
}

#[test]
fn a_function_returns_only_the_loans_it_declares() {
    check_contract(
        "main_array_region_text_elements",
        "middle",
        &[(
            "/returns/*",
            Change::Repeat,
            "retained return must name a unique live input source",
        )],
    );
    check_contract(
        "main_readiness_set_construction",
        "Doria\\Std\\Io\\ReadinessSet::begin",
        &[(
            "/returns/*/inherited",
            Change::Set("true"),
            "return loses or outlives a retained source loan",
        )],
    );
    check_all(&[
        Case {
            example: "main_callback_retained_cleanup",
            function: Some("capture"),
            place: "/return_borrow/source",
            change: Change::Set(r#"{"Parameter":5}"#),
            message: "return-borrow source parameter does not exist",
        },
        Case {
            example: "main_callback_retained_cleanup",
            function: Some("capture"),
            place: "/return_borrow/lifetime",
            change: Change::Set(r#""LastUse""#),
            message: "retained return signature shortens a cleanup-dependent source loan",
        },
        Case {
            example: "main_callback_retained_cleanup",
            function: Some("capture"),
            place: "/blocks/*/statements/0",
            change: Change::Repeat,
            message: "retained source contract is duplicated",
        },
    ]);
}

#[test]
fn a_constructor_keeps_only_the_inputs_it_declares() {
    check_contract(
        "main_callback_retained_cleanup",
        "Cursor::__construct",
        &[
            (
                "/constructs/*/local",
                Change::Set("0"),
                "constructed source must borrow an input or inherit an input's loans until cleanup",
            ),
            (
                "/constructs/*/owned_path",
                Change::Set(r#"[{"class":0,"index":0}]"#),
                "retained source path must name stored owning properties",
            ),
            (
                "/promotions/*",
                Change::Repeat,
                "retained promotion must match its constructor input's type and access",
            ),
        ],
    );
    check_contract(
        "main_stage35a_transferred_closure",
        "CallbackOwner::__construct",
        &[
            (
                "/independent_parameters/*",
                Change::Repeat,
                "retained source precondition names an invalid or duplicate parameter",
            ),
            (
                "/promotions",
                Change::Set(r#"[[{"class":0,"index":0},1]]"#),
                "retained promotion must name a borrowed field",
            ),
        ],
    );
    check_all(&[Case {
        example: "main_stage35a_transferred_closure",
        function: Some("CallbackOwner::__construct"),
        place: "/blocks/*/statements/0",
        change: Change::Remove,
        message: "retained source loan escapes into independent ownership",
    }]);
}

#[test]
fn a_virtual_call_has_an_entry_in_every_class_it_can_reach() {
    check_all(&[
        Case {
            example: "main_stage34_inheritance_generic_virtual",
            function: None,
            place: "/classes/*/virtual_methods",
            change: Change::Set("[]"),
            message: "retained virtual call has no method entry",
        },
        Case {
            example: "main_stage34_inheritance_generic_virtual",
            function: None,
            place: "/classes/*/virtual_methods/*/implementation",
            change: Change::Set("null"),
            message: "virtual call can enter an inactive method slot",
        },
        Case {
            example: "main_stage34_inheritance_generic_virtual",
            function: None,
            place: "/classes/*/virtual_methods/*/family/declaration/start",
            change: Change::Set("0"),
            message: "virtual slot changes its inherited canonical identity",
        },
    ]);
}

#[test]
fn a_writable_access_cannot_cross_a_live_view() {
    check_all(&[Case {
        example: "main_stage25a_stored_access",
        function: Some("main"),
        place: "/blocks/6/statements/*",
        change: Change::Move,
        message: "source access conflicts with a live borrowed view",
    }]);
}

/// The proofs behind these checks read the missing part without asking again
/// where it should be; their own guards are tested beside them.
#[test]
fn a_missing_part_is_rejected_before_a_proof_needs_it() {
    check_all(&[
        Case {
            example: "main_stage35_interface_inherited_generic",
            function: None,
            place: "/interface_vtables/*/methods",
            change: Change::Set("[]"),
            message: "interface vtable does not match its contract shape",
        },
        Case {
            example: "main_ambient_io_callbacks",
            function: Some("main"),
            place: "/blocks/*/terminator/CheckedIndirectCall/args",
            change: Change::Set("[]"),
            message: "indirect call expects",
        },
        Case {
            example: "main_byte_region_nullable",
            function: Some("__doria_closure_1"),
            place: "/closure",
            change: Change::Set("null"),
            message: "closure descriptor entry function lacks closure metadata",
        },
        Case {
            example: "main_byte_region_nullable",
            function: Some("__doria_closure_1"),
            place: "/closure/capture_locals/*/0",
            change: Change::Set("99"),
            message: "synthetic closure capture local has the wrong field or type",
        },
        Case {
            example: "main_checked_error_collections",
            function: None,
            place: "/collection_types/*/key",
            change: Change::Set("null"),
            message: "has an invalid key-type shape",
        },
    ]);
}

/// One line of `mir_rejections.tsv`: example, function (`-` for the program's
/// tables), place, change and message.
fn table_case(line: &str) -> Case<'_> {
    let [example, function, place, change, message] = line.split('\t').collect::<Vec<_>>()[..]
    else {
        panic!("a case has five columns: {line}");
    };
    Case {
        example,
        function: (function != "-").then_some(function),
        place,
        change: match change {
            "remove" => Change::Remove,
            "repeat" => Change::Repeat,
            "swap" => Change::Swap,
            "move" => Change::Move,
            "other-number" => Change::OtherNumber,
            change => Change::Set(
                change
                    .strip_prefix("set ")
                    .unwrap_or_else(|| panic!("unknown change `{change}`")),
            ),
        },
        message,
    }
}

/// Checks every fourth example of the table, starting at `part`.
fn check_table(part: usize) {
    let table = include_str!("fixtures/mir_rejections.tsv");
    let mut examples = BTreeMap::<&str, Vec<Case<'_>>>::new();
    for line in table.lines().filter(|line| !line.starts_with('#')) {
        let case = table_case(line);
        examples.entry(case.example).or_default().push(case);
    }
    let mut missing = Vec::new();
    for (example, cases) in examples.iter().skip(part).step_by(4) {
        let program = lowered(example);
        for case in cases {
            if !answers(case, &program, |answer| says(&answer, case.message)) {
                missing.push(format!("{example} at {}: {}", case.place, case.message));
            }
        }
    }
    assert!(missing.is_empty(), "not rejected as expected: {missing:#?}");
}

#[test]
fn the_first_part_of_the_table_is_rejected() {
    check_table(0);
}

#[test]
fn the_second_part_of_the_table_is_rejected() {
    check_table(1);
}

#[test]
fn the_third_part_of_the_table_is_rejected() {
    check_table(2);
}

#[test]
fn the_fourth_part_of_the_table_is_rejected() {
    check_table(3);
}
