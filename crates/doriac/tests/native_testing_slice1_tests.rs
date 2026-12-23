use doriac::build_plan::{
    BuildNativeProfile, BuildPlan, BuildPlanDocument, CompilerOptions, CompilerTarget,
    GeneratedFor, NamespaceMapping, Package, SelectedTarget, Source, SourceOrigin, SourceScope,
    TargetKind,
};
use doriac::compilation_graph::{analyze_compilation_graph_for_ide, load_compilation_graph};
use doriac::source_provider::InMemorySourceProvider;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const PACKAGE: &str = "acme/tests";
const TEST_SOURCE: &str = "acme/tests:tests.doria";

fn document(scope: SourceScope, generated_for: Option<GeneratedFor>) -> BuildPlanDocument {
    BuildPlanDocument {
        path: "build-plan.json".to_string(),
        directory: std::env::current_dir().expect("current directory"),
        text: String::new(),
        plan: BuildPlan {
            schema_version: 1,
            edition: "2026".to_string(),
            root_package: PACKAGE.to_string(),
            selected_target: SelectedTarget {
                package: PACKAGE.to_string(),
                name: "tests".to_string(),
                kind: TargetKind::Library,
                entry_source: None,
                active_scopes: vec![
                    SourceScope::Main,
                    SourceScope::Development,
                    SourceScope::Generated,
                ],
                windows_subsystem: None,
            },
            packages: vec![Package {
                identity: PACKAGE.to_string(),
                root: ".".to_string(),
                namespace_mappings: vec![NamespaceMapping {
                    prefix: String::new(),
                    path: String::new(),
                    scope,
                    generated_for,
                }],
                sources: vec![Source {
                    identity: TEST_SOURCE.to_string(),
                    path: "tests.doria".to_string(),
                    scope,
                    origin: if scope == SourceScope::Generated {
                        SourceOrigin::Generated
                    } else {
                        SourceOrigin::Explicit
                    },
                    generated_for,
                }],
                dependencies: Vec::new(),
                native_libraries: Vec::new(),
                unsafe_policy: None,
            }],
            compiler: CompilerOptions {
                target: CompilerTarget::Debug,
                native_profile: None,
                target_triple: None,
            },
        },
    }
}

fn graph(
    source: &str,
    scope: SourceScope,
    generated_for: Option<GeneratedFor>,
) -> doriac::compilation_graph::CompilationGraph {
    let mut provider = InMemorySourceProvider::new();
    provider.insert(PACKAGE, "tests.doria", source);
    load_compilation_graph(&document(scope, generated_for), &provider).expect("test graph")
}

fn dispatcher_graph(
    test_source: &str,
    dispatcher: &str,
    target: CompilerTarget,
    native_profile: Option<BuildNativeProfile>,
) -> doriac::compilation_graph::CompilationGraph {
    let test_identity = format!("{PACKAGE}:tests.doria");
    let dispatcher_identity = format!("{PACKAGE}:dispatcher.doria");
    let document = BuildPlanDocument {
        path: "build-plan.json".to_string(),
        directory: std::env::current_dir().expect("current directory"),
        text: String::new(),
        plan: BuildPlan {
            schema_version: 1,
            edition: "2026".to_string(),
            root_package: PACKAGE.to_string(),
            selected_target: SelectedTarget {
                package: PACKAGE.to_string(),
                name: "tests".to_string(),
                kind: TargetKind::Binary,
                entry_source: Some(dispatcher_identity.clone()),
                active_scopes: vec![
                    SourceScope::Main,
                    SourceScope::Development,
                    SourceScope::Generated,
                ],
                windows_subsystem: None,
            },
            packages: vec![Package {
                identity: PACKAGE.to_string(),
                root: ".".to_string(),
                namespace_mappings: vec![
                    NamespaceMapping {
                        prefix: String::new(),
                        path: String::new(),
                        scope: SourceScope::Development,
                        generated_for: None,
                    },
                    NamespaceMapping {
                        prefix: String::new(),
                        path: String::new(),
                        scope: SourceScope::Generated,
                        generated_for: Some(GeneratedFor::Development),
                    },
                ],
                sources: vec![
                    Source {
                        identity: test_identity,
                        path: "tests.doria".to_string(),
                        scope: SourceScope::Development,
                        origin: SourceOrigin::Explicit,
                        generated_for: None,
                    },
                    Source {
                        identity: dispatcher_identity,
                        path: "dispatcher.doria".to_string(),
                        scope: SourceScope::Generated,
                        origin: SourceOrigin::Entry,
                        generated_for: Some(GeneratedFor::Development),
                    },
                ],
                dependencies: Vec::new(),
                native_libraries: Vec::new(),
                unsafe_policy: None,
            }],
            compiler: CompilerOptions {
                target,
                native_profile,
                target_triple: None,
            },
        },
    };
    let mut provider = InMemorySourceProvider::new();
    provider.insert(PACKAGE, "tests.doria", test_source);
    provider.insert(PACKAGE, "dispatcher.doria", dispatcher);
    load_compilation_graph(&document, &provider).expect("dispatcher graph")
}

fn assertion_mir(source: &str) -> doriac::mir::Program {
    let metadata =
        doriac::metadata_compilation_graph_v3(&graph(source, SourceScope::Development, None))
            .expect("assertion metadata");
    let callable = &metadata.tests[0]
        .callable
        .as_ref()
        .expect("generated assertion callable")
        .canonical_name;
    doriac::lower_compilation_graph_to_mir(&dispatcher_graph(
        source,
        &format!("function main(): void {{ {callable}(); }}"),
        CompilerTarget::Debug,
        None,
    ))
    .expect("valid assertion source should lower")
}

fn assertion_plan_mut(program: &mut doriac::mir::Program) -> &mut doriac::mir::AssertionPlan {
    program
        .functions
        .iter_mut()
        .flat_map(|function| &mut function.blocks)
        .flat_map(|block| &mut block.statements)
        .find_map(|statement| match statement {
            doriac::mir::Statement::ControlFlowPlan(doriac::mir::ControlFlowPlan::Assertion(
                plan,
            )) => Some(plan.as_mut()),
            _ => None,
        })
        .expect("assertion plan")
}

fn assert_malformed_assertion_mir(program: &doriac::mir::Program, expected: &str) {
    let error = doriac::mir_validation::validate_program(program)
        .expect_err("malformed assertion MIR must stop before backend execution");
    assert!(
        error.message.contains(expected),
        "expected {expected:?}, got {:?}",
        error.message
    );
}

fn temporary_path(extension: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time after epoch")
        .as_nanos();
    loop {
        let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir().join(format!(
            "doriac-native-testing-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        if !extension.is_empty() {
            path.set_extension(extension);
        }
        match fs::File::create_new(&path) {
            Ok(_) => return path,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("reserve temporary file {}: {error}", path.display()),
        }
    }
}

#[test]
fn temporary_artifacts_are_reserved_independently_across_threads() {
    let workers = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                (0..32)
                    .map(|_| {
                        let path = temporary_path("out");
                        assert_eq!(
                            fs::File::create_new(&path).unwrap_err().kind(),
                            std::io::ErrorKind::AlreadyExists
                        );
                        path
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    let paths = workers
        .into_iter()
        .flat_map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        paths.iter().collect::<std::collections::HashSet<_>>().len(),
        paths.len()
    );
    for path in paths {
        fs::remove_file(path).unwrap();
    }
}

fn run_emitted(output: doriac::backend::BackendOutput) -> std::process::Output {
    let doriac::backend::BackendOutput::Executable {
        bytes, extension, ..
    } = output
    else {
        panic!("native backend must emit an executable");
    };
    let path = temporary_path(&extension);
    fs::write(&path, bytes).expect("write executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&path)
            .expect("executable metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("executable permissions");
    }
    let output = doriac::native_process::spawn(
        Command::new(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .and_then(|child| child.wait_with_output())
    .expect("run executable");
    let _ = fs::remove_file(path);
    output
}

fn run_emitted_with_assertion_outcome(
    output: doriac::backend::BackendOutput,
) -> (std::process::Output, Vec<u8>) {
    let doriac::backend::BackendOutput::Executable {
        bytes, extension, ..
    } = output
    else {
        panic!("native backend must emit an executable");
    };
    let path = temporary_path(&extension);
    let outcome = temporary_path("outcome");
    fs::write(&path, bytes).expect("write executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&path)
            .expect("executable metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("executable permissions");
    }
    let output = doriac::native_process::spawn(
        Command::new(&path)
            .env("DORIA_RUNTIME_OUTCOME_V2", &outcome)
            .env("DORIA_RUNTIME_OUTCOME_V3", &outcome)
            .env("DORIA_RUNTIME_OUTCOME_V4", &outcome)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .and_then(|child| child.wait_with_output())
    .expect("run executable");
    let payload = fs::read(&outcome).unwrap_or_else(|error| {
        panic!(
            "assertion outcome {} from {}: {error}; status {}, stdout {:?}, stderr {:?}",
            outcome.display(),
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        )
    });
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(outcome);
    (output, payload)
}

fn first_behavioral_dispatcher(source: &str) -> String {
    let metadata =
        doriac::metadata_compilation_graph_v3(&graph(source, SourceScope::Development, None))
            .expect("behavioral metadata");
    let callable = &metadata.tests[0]
        .callable
        .as_ref()
        .expect("generated callable")
        .canonical_name;
    format!("function main(): void {{ {callable}(); }}")
}

fn assert_behavioral_output_on_every_enabled_backend(source: &str, expected_stdout: &[u8]) {
    assert_behavioral_output(source, expected_stdout, true);
}

fn assert_behavioral_output_on_native_backends(source: &str, expected_stdout: &[u8]) {
    assert_behavioral_output(source, expected_stdout, false);
}

fn assert_behavioral_output(source: &str, expected_stdout: &[u8], include_php: bool) {
    let dispatcher = first_behavioral_dispatcher(source);
    let debug = doriac::compile_compilation_graph(&dispatcher_graph(
        source,
        &dispatcher,
        CompilerTarget::Debug,
        None,
    ))
    .expect("debug dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = debug else {
        panic!("debug backend must emit text");
    };
    assert!(
        contents.contains(&format!(
            "stdout: {}",
            String::from_utf8_lossy(expected_stdout)
        )),
        "{contents}"
    );

    if Command::new(if cfg!(windows) { "cl.exe" } else { "cc" })
        .arg("--version")
        .output()
        .is_ok()
    {
        for profile in [BuildNativeProfile::Fast, BuildNativeProfile::Release] {
            if !profile.native().is_available() {
                continue;
            }
            let native = doriac::compile_compilation_graph(&dispatcher_graph(
                source,
                &dispatcher,
                CompilerTarget::Native,
                Some(profile),
            ))
            .unwrap_or_else(|error| panic!("{profile:?} dispatcher: {error:?}"));
            let output = run_emitted(native);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{profile:?}: status {}, stdout {:?}, stderr {:?}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stdout, expected_stdout, "{profile:?}");
            assert!(
                output.stderr.is_empty(),
                "{profile:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    if include_php && Command::new("php").arg("--version").output().is_ok() {
        let php = doriac::compile_compilation_graph(&dispatcher_graph(
            source,
            &dispatcher,
            CompilerTarget::Php,
            None,
        ))
        .expect("PHP dispatcher");
        let doriac::backend::BackendOutput::Text { contents, .. } = php else {
            panic!("PHP backend must emit text");
        };
        for forbidden in ["assert(", "PHPUnit", "Pest", "Reflection", "testRegistry"] {
            assert!(
                !contents.contains(forbidden),
                "generated PHP contains {forbidden}"
            );
        }
        let path = temporary_path("php");
        fs::write(&path, contents).expect("write PHP");
        let lint = Command::new("php")
            .arg("-l")
            .arg(&path)
            .output()
            .expect("lint PHP");
        assert!(
            lint.status.success(),
            "{}",
            String::from_utf8_lossy(&lint.stderr)
        );
        let output = Command::new("php").arg(&path).output().expect("run PHP");
        let _ = fs::remove_file(path);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, expected_stdout);
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn assert_behavioral_failure_on_every_enabled_backend(source: &str, expected_facts: &[&str]) {
    let dispatcher = first_behavioral_dispatcher(source);
    let assert_facts = |label: &str, payload: &[u8]| {
        for expected in expected_facts {
            assert!(
                payload
                    .windows(expected.len())
                    .any(|window| window == expected.as_bytes()),
                "{label}: missing {expected:?} in {}",
                String::from_utf8_lossy(payload)
            );
        }
    };

    let debug = doriac::compile_compilation_graph(&dispatcher_graph(
        source,
        &dispatcher,
        CompilerTarget::Debug,
        None,
    ))
    .expect("debug failing dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = debug else {
        panic!("debug backend must emit text");
    };
    assert!(
        contents.contains("Error[R1001]: Assertion Failed"),
        "{contents}"
    );

    if Command::new(if cfg!(windows) { "cl.exe" } else { "cc" })
        .arg("--version")
        .output()
        .is_ok()
    {
        for profile in [BuildNativeProfile::Fast, BuildNativeProfile::Release] {
            if !profile.native().is_available() {
                continue;
            }
            let native = doriac::compile_compilation_graph(&dispatcher_graph(
                source,
                &dispatcher,
                CompilerTarget::Native,
                Some(profile),
            ))
            .unwrap_or_else(|error| panic!("{profile:?} failing dispatcher: {error:?}"));
            let (output, payload) = run_emitted_with_assertion_outcome(native);
            assert_eq!(output.status.code(), Some(70), "{profile:?}");
            assert!(
                output.stderr.is_empty(),
                "{profile:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(payload.starts_with(b"DORIAO4\0\x04\0"), "{profile:?}");
            assert_facts(&format!("{profile:?}"), &payload);
        }
    }

    if Command::new("php").arg("--version").output().is_ok() {
        let php = doriac::compile_compilation_graph(&dispatcher_graph(
            source,
            &dispatcher,
            CompilerTarget::Php,
            None,
        ))
        .expect("PHP failing dispatcher");
        let doriac::backend::BackendOutput::Text { contents, .. } = php else {
            panic!("PHP backend must emit text");
        };
        let path = temporary_path("php");
        let outcome = temporary_path("outcome");
        fs::write(&path, contents).expect("write PHP failing dispatcher");
        let lint = Command::new("php")
            .arg("-l")
            .arg(&path)
            .output()
            .expect("lint PHP failing dispatcher");
        assert!(
            lint.status.success(),
            "{}",
            String::from_utf8_lossy(&lint.stderr)
        );
        let output = Command::new("php")
            .env("DORIA_RUNTIME_OUTCOME_V2", &outcome)
            .env("DORIA_RUNTIME_OUTCOME_V3", &outcome)
            .env("DORIA_RUNTIME_OUTCOME_V4", &outcome)
            .arg(&path)
            .output()
            .expect("run PHP failing dispatcher");
        let payload = fs::read(&outcome).unwrap_or_else(|error| {
            panic!(
                "PHP assertion outcome: {error}; status={:?}; stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(outcome);
        assert_eq!(output.status.code(), Some(70));
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(payload.starts_with(b"DORIAO4\0\x04\0"));
        assert_facts("PHP", &payload);
    }
}

fn assert_behavioral_panic_on_every_enabled_backend(source: &str) {
    let dispatcher = first_behavioral_dispatcher(source);
    let debug = doriac::compile_compilation_graph(&dispatcher_graph(
        source,
        &dispatcher,
        CompilerTarget::Debug,
        None,
    ))
    .expect("debug panic dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = debug else {
        panic!("debug backend must emit text");
    };
    assert!(contents.contains("exit_status: 101"), "{contents}");
    assert!(contents.contains("P1000"), "{contents}");

    if Command::new(if cfg!(windows) { "cl.exe" } else { "cc" })
        .arg("--version")
        .output()
        .is_ok()
    {
        for profile in [BuildNativeProfile::Fast, BuildNativeProfile::Release] {
            if !profile.native().is_available() {
                continue;
            }
            let native = doriac::compile_compilation_graph(&dispatcher_graph(
                source,
                &dispatcher,
                CompilerTarget::Native,
                Some(profile),
            ))
            .unwrap_or_else(|error| panic!("{profile:?} panic dispatcher: {error:?}"));
            let (output, payload) = run_emitted_with_assertion_outcome(native);
            assert_eq!(output.status.code(), Some(101), "{profile:?}");
            assert!(payload.starts_with(b"DORIAO2\0\x02\0"), "{profile:?}");
            assert!(
                !payload.windows(8).any(|window| window == b"DORIAO4"),
                "{profile:?}"
            );
        }
    }

    if Command::new("php").arg("--version").output().is_ok() {
        let php = doriac::compile_compilation_graph(&dispatcher_graph(
            source,
            &dispatcher,
            CompilerTarget::Php,
            None,
        ))
        .expect("PHP panic dispatcher");
        let doriac::backend::BackendOutput::Text { contents, .. } = php else {
            panic!("PHP backend must emit text");
        };
        let path = temporary_path("php");
        let outcome = temporary_path("outcome");
        fs::write(&path, contents).expect("write PHP panic dispatcher");
        let output = Command::new("php")
            .env("DORIA_RUNTIME_OUTCOME_V2", &outcome)
            .env("DORIA_RUNTIME_OUTCOME_V3", &outcome)
            .env("DORIA_RUNTIME_OUTCOME_V4", &outcome)
            .arg(&path)
            .output()
            .expect("run PHP panic dispatcher");
        let payload = fs::read(&outcome).expect("PHP panic outcome");
        let _ = fs::remove_file(outcome);
        assert_eq!(output.status.code(), Some(101));
        assert!(payload.starts_with(b"DORIAO2\0\x02\0"), "{payload:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");

        let human = Command::new("php")
            .env_remove("DORIA_RUNTIME_OUTCOME_V2")
            .env_remove("DORIA_RUNTIME_OUTCOME_V3")
            .env_remove("DORIA_RUNTIME_OUTCOME_V4")
            .arg(&path)
            .output()
            .expect("run human PHP panic dispatcher");
        let _ = fs::remove_file(path);
        assert_eq!(human.status.code(), Some(101));
        assert!(human.stdout.is_empty(), "{human:?}");
        assert!(
            String::from_utf8_lossy(&human.stderr).contains("Program Panicked"),
            "{}",
            String::from_utf8_lossy(&human.stderr)
        );
    }
}

#[test]
fn behavioral_declarations_elaborate_into_unified_metadata_and_hir() {
    let source = r#"
use Doria\Std\Test\{describe, it, test as scenario};

const string SUBJECT = "Shopping " . "Cart";

#[Test]
function lowLevel(): void {}

describe(SUBJECT, function (): void {
    describe("when empty", function (): void {
        it("has zero total", function (): void {
            echo "behavioral\n";
        });
    });

    scenario("accepts alias", fn() => writeGreeting());
});

function writeGreeting(): void {
    echo "alias\n";
}
"#;
    let graph = graph(source, SourceScope::Development, None);
    let analysis = analyze_compilation_graph_for_ide(&graph);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:#?}",
        analysis.diagnostics
    );

    let metadata = doriac::metadata_compilation_graph_v3(&graph).expect("schema 3 metadata");
    assert_eq!(metadata.schema_version, 3);
    assert_eq!(metadata.test_suites.len(), 2);
    assert_eq!(metadata.tests.len(), 3);
    let behavioral = metadata
        .tests
        .iter()
        .filter(|test| {
            matches!(
                test.origin,
                doriac::attributes::MetadataTestOriginV3::Behavioral
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(behavioral.len(), 2);
    assert_eq!(
        behavioral[0].display_name,
        "Shopping Cart > when empty > has zero total"
    );
    assert!(behavioral.iter().all(|test| test.executable));
    assert!(behavioral.iter().all(|test| test.callable.is_some()));
    assert!(behavioral.iter().all(|test| {
        test.callable
            .as_ref()
            .is_some_and(|callable| callable.canonical_name.contains("__doria_test_"))
    }));
    let low_level = metadata
        .tests
        .iter()
        .find(|test| {
            matches!(
                test.origin,
                doriac::attributes::MetadataTestOriginV3::Attribute
            )
        })
        .expect("low-level test projection");
    assert_eq!(low_level.display_name, "lowLevel");
    assert!(low_level.executable);

    let hir = doriac::lower_compilation_graph(&graph).expect("test HIR");
    assert_eq!(hir.test_suites.len(), 2);
    assert_eq!(hir.tests.len(), 3);
    assert!(!hir
        .items
        .iter()
        .any(|item| matches!(item, doriac::hir::Item::Statement(_))));
    assert_eq!(
        hir.items
            .iter()
            .filter(|item| matches!(item, doriac::hir::Item::Function(function) if function.name.contains("__doria_test_")))
            .count(),
        2
    );
    let mir = doriac::lower_compilation_graph_to_mir(&graph).expect("ordinary generated MIR");
    assert!(mir
        .functions
        .iter()
        .any(|function| function.name.contains("__doria_test_")));
}

#[test]
fn behavioral_elaboration_preserves_authored_import_alias_facts() {
    let source = r#"
use Doria\Std\Io\IoError as Failure;

function inspect(Failure $failure): Failure {
    return $failure;
}
"#;
    let analysis =
        analyze_compilation_graph_for_ide(&graph(source, SourceScope::Development, None));
    assert!(
        analysis.diagnostics.is_empty(),
        "{:#?}",
        analysis.diagnostics
    );
    let alias_references = analysis
        .semantic_info
        .global_symbols
        .references
        .iter()
        .filter(|reference| reference.source_spelling == "Failure")
        .collect::<Vec<_>>();
    assert_eq!(alias_references.len(), 2);
    assert!(alias_references.iter().all(|reference| {
        reference.import_alias.as_deref() == Some("Failure")
            && reference.symbol_id.qualified_name == "Doria\\Std\\Io\\IoError"
    }));
}

#[test]
fn behavioral_identity_and_metadata_are_deterministic() {
    let source = r#"
use Doria\Std\Test\it;
it("stable", function (): void {});
"#;
    let graph = graph(source, SourceScope::Development, None);
    let first = doriac::metadata_compilation_graph_v3(&graph).expect("first metadata");
    let second = doriac::metadata_compilation_graph_v3(&graph).expect("second metadata");
    assert_eq!(first, second);
    assert_eq!(first.tests[0].identity, second.tests[0].identity);
}

#[test]
fn generated_behavioral_callables_preserve_required_and_ambient_effects() {
    let source = r#"
use Doria\Std\Test\it;

internal class Failure implements Error
{
    function __construct(string $message) {}
}

function fail(): void throws Failure
{
    throw new Failure("stop");
}

it("effects", function (): void {
    echo "ambient";
    fail();
});
"#;
    let metadata =
        doriac::metadata_compilation_graph_v3(&graph(source, SourceScope::Development, None))
            .expect("effectful behavioral metadata");
    let generated_identity = &metadata.tests[0]
        .callable
        .as_ref()
        .expect("generated callable")
        .identity;
    let generated = metadata
        .callables
        .iter()
        .find(|callable| &callable.identity == generated_identity)
        .expect("generated callable metadata");
    assert_eq!(generated.required_effects, ["Failure"]);
    assert_eq!(generated.ambient_effects, ["Doria\\Std\\Io\\IoError"]);
}

#[test]
fn generated_development_sources_are_accepted_but_main_sources_are_not() {
    let source = r#"
use Doria\Std\Test\it;
it("scoped", function (): void {});
"#;
    let generated = graph(
        source,
        SourceScope::Generated,
        Some(GeneratedFor::Development),
    );
    assert!(analyze_compilation_graph_for_ide(&generated)
        .diagnostics
        .is_empty());

    let main = graph(source, SourceScope::Main, None);
    let diagnostics = analyze_compilation_graph_for_ide(&main).diagnostics;
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "E0701")
            .count(),
        1,
        "{diagnostics:#?}"
    );
    assert!(!diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "E0683"));
}

#[test]
fn malformed_behavioral_shapes_and_unterminated_expectations_have_single_boundaries() {
    let source = r#"
use Doria\Std\Test\{describe, it, expect, fail};
describe("bad", function (): void { echo "setup"; });
it("parameters", function (int $value): void {});
function malformed(): void { expect(1); }
"#;
    let graph = graph(source, SourceScope::Development, None);
    let diagnostics = analyze_compilation_graph_for_ide(&graph).diagnostics;
    assert!(diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "E0708"));
    assert!(diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "E0706"));
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "E0714")
            .count(),
        1,
        "{diagnostics:#?}"
    );
    assert!(!diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "E0710"));
}

#[test]
fn compiler_publishes_typed_matcher_candidates_for_incomplete_expectations() {
    let source = r#"
use Doria\Std\Test\expect;

function integerCase(int $value): void { expect($value)->completionPlaceholder(); }
function nullableCase(?int $value): void { expect($value)->completionPlaceholder(); }
function booleanCase(bool $value): void { expect($value)->not->completionPlaceholder(); }
function stringCase(string $value): void { expect($value)->completionPlaceholder(); }
function bytesCase(Bytes $value): void { expect($value)->completionPlaceholder(); }
function listCase(List<int> $value): void { expect($value)->completionPlaceholder(); }
function unsupportedListCase(List<Bytes> $value): void { expect($value)->completionPlaceholder(); }
function dictionaryCase(Dictionary<string, int> $value): void { expect($value)->completionPlaceholder(); }
function callableCase(function(): void $value): void { expect($value)->completionPlaceholder(); }
"#;
    let analysis =
        analyze_compilation_graph_for_ide(&graph(source, SourceScope::Development, None));
    let facts = analysis
        .semantic_info
        .assertion_completions
        .values()
        .collect::<Vec<_>>();
    assert_eq!(facts.len(), 9, "{:#?}", analysis.diagnostics);

    let matcher_names = |predicate: &dyn Fn(&doriac::types::ResolvedType) -> bool,
                         negated: bool| {
        let fact = facts
            .iter()
            .find(|fact| fact.negated == negated && predicate(&fact.actual_type))
            .expect("typed assertion completion fact");
        let mut names = fact
            .matchers
            .iter()
            .map(|matcher| matcher.source_name())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let assert_names = |actual: Vec<&str>, expected: &[&str]| {
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    };

    assert_names(
        matcher_names(
            &|ty| matches!(ty, doriac::types::ResolvedType::Integer(_)),
            false,
        ),
        &[
            "toBeGreaterThan",
            "toBeGreaterThanOrEqual",
            "toBeLessThan",
            "toBeLessThanOrEqual",
            "toEqual",
        ],
    );
    assert_names(
        matcher_names(
            &|ty| matches!(ty, doriac::types::ResolvedType::Nullable(_)),
            false,
        ),
        &["toBeNull"],
    );
    assert_names(
        matcher_names(&|ty| matches!(ty, doriac::types::ResolvedType::Bool), true),
        &[
            "toBeFalse",
            "toBeGreaterThan",
            "toBeGreaterThanOrEqual",
            "toBeLessThan",
            "toBeLessThanOrEqual",
            "toBeTrue",
            "toEqual",
        ],
    );
    assert_names(
        matcher_names(
            &|ty| matches!(ty, doriac::types::ResolvedType::String),
            false,
        ),
        &[
            "toBeEmpty",
            "toBeGreaterThan",
            "toBeGreaterThanOrEqual",
            "toContain",
            "toEndWith",
            "toEqual",
            "toBeLessThan",
            "toBeLessThanOrEqual",
            "toStartWith",
        ],
    );
    assert_names(
        matcher_names(
            &|ty| matches!(ty, doriac::types::ResolvedType::Bytes),
            false,
        ),
        &["toBeEmpty", "toEqual", "toHaveCount"],
    );
    assert_names(
        matcher_names(
            &|ty| {
                matches!(ty, doriac::types::ResolvedType::List(element)
                if matches!(element.as_ref(), doriac::types::ResolvedType::Integer(_)))
            },
            false,
        ),
        &["toBeEmpty", "toContain", "toHaveCount"],
    );
    assert_names(
        matcher_names(
            &|ty| {
                matches!(ty, doriac::types::ResolvedType::List(element)
                if matches!(element.as_ref(), doriac::types::ResolvedType::Bytes))
            },
            false,
        ),
        &["toBeEmpty", "toHaveCount"],
    );
    assert_names(
        matcher_names(
            &|ty| matches!(ty, doriac::types::ResolvedType::Dictionary(_, _)),
            false,
        ),
        &["toBeEmpty", "toHaveCount", "toHaveKey", "toHaveValue"],
    );
    assert_names(
        matcher_names(
            &|ty| matches!(ty, doriac::types::ResolvedType::Function(_)),
            false,
        ),
        &["toThrow"],
    );
}

#[test]
fn source_ide_analysis_preserves_development_scope_for_completion_recovery() {
    let source = r#"
use Doria\Std\Test\expect;
function integerCase(int $value): void { expect($value)->completionPlaceholder(); }
"#;
    let compilation = doriac::names::CompilationContext::standalone("tests.doria");
    let source_context = doriac::testing::SourceSemanticContext {
        compilation,
        scope: SourceScope::Development,
        origin: SourceOrigin::Explicit,
        generated_for: None,
    };
    let (_, analysis) =
        doriac::analyze_source_for_ide_with_source_context("tests.doria", source, source_context)
            .expect("development source analysis");

    let completion = analysis
        .info
        .assertion_completions
        .values()
        .next()
        .expect("typed assertion completion");
    assert!(completion
        .matchers
        .iter()
        .any(|matcher| matcher.source_name() == "toEqual"));
}

#[test]
fn user_functions_with_test_like_short_names_remain_ordinary() {
    let source = r#"
function it(string $name): void { echo $name; }
function main(): void { it("ordinary"); }
"#;
    doriac::check_source("ordinary.doria", source).expect("ordinary short-name function");
}

#[test]
fn nested_test_references_do_not_reclassify_the_outer_call() {
    let source = r#"
use Doria\Std\Test\it;

function wrapper(string $name, function(): void $body): void {}

wrapper("outer", function (): void {
    it("nested", function (): void {});
});
"#;
    let analysis =
        analyze_compilation_graph_for_ide(&graph(source, SourceScope::Development, None));

    assert!(
        analysis.semantic_info.test_semantics.tests.is_empty(),
        "a nested test reference must not turn its containing call into a test: {:#?}",
        analysis.semantic_info.test_semantics.tests
    );
    assert!(
        analysis
            .semantic_info
            .test_semantics
            .compiler_elided_statement_spans
            .is_empty(),
        "the ordinary outer call must remain in the authored program"
    );
}

#[test]
fn invalid_constants_do_not_erase_valid_test_descriptions() {
    let source = r#"
use Doria\Std\Test\it;

const string NAME = "works";
const int BROKEN = 1 / 0;

it(NAME, function (): void {});
"#;
    let analysis =
        analyze_compilation_graph_for_ide(&graph(source, SourceScope::Development, None));

    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.starts_with("E04")),
        "the invalid constant must retain its own diagnostic: {:#?}",
        analysis.diagnostics
    );
    assert!(
        analysis
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != "E0704"),
        "an unrelated constant failure must not invalidate NAME: {:#?}",
        analysis.diagnostics
    );
    assert_eq!(analysis.semantic_info.test_semantics.tests.len(), 1);
    assert_eq!(
        analysis.semantic_info.test_semantics.tests[0].display_name,
        "works"
    );
}

#[test]
fn metadata_schema_three_is_strict_and_older_schemas_remain_disjoint() {
    let source = "function main(): void {}";
    let v1 = serde_json::to_string(&doriac::metadata_source("main.doria", source).unwrap())
        .expect("schema 1 JSON");
    let v2 = serde_json::to_string(&doriac::metadata_source_v2("main.doria", source).unwrap())
        .expect("schema 2 JSON");
    let v3 = doriac::metadata_source_v3("main.doria", source).unwrap();
    let v3_json = serde_json::to_string(&v3).expect("schema 3 JSON");
    assert!(!v1.contains("callables"));
    assert!(!v1.contains("testSuites"));
    assert!(v2.contains("callables"));
    assert!(!v2.contains("testSuites"));
    assert!(v3_json.find("\"callables\"").unwrap() < v3_json.find("\"testSuites\"").unwrap());
    assert!(v3_json.find("\"testSuites\"").unwrap() < v3_json.find("\"tests\"").unwrap());
    assert!(v3.test_suites.is_empty());
    assert!(v3.tests.is_empty());

    let mut value = serde_json::to_value(&v3).expect("schema 3 value");
    value
        .as_object_mut()
        .expect("schema 3 object")
        .insert("unexpected".to_string(), serde_json::Value::Bool(true));
    assert!(
        serde_json::from_value::<doriac::attributes::AttributeMetadataDocumentV3>(value).is_err()
    );
}

#[test]
fn test_identity_and_graph_invalidation_are_source_aware() {
    let first_source = r#"
use Doria\Std\Test\it;
it("stable", function (): void { echo "a"; });
"#;
    let second_source = first_source.replace("\"a\"", "\"b\"");
    let renamed_source = first_source.replace("stable", "renamed");
    let first_graph = graph(first_source, SourceScope::Development, None);
    let second_graph = graph(&second_source, SourceScope::Development, None);
    let renamed_graph = graph(&renamed_source, SourceScope::Development, None);
    let first = doriac::metadata_compilation_graph_v3(&first_graph).unwrap();
    let second = doriac::metadata_compilation_graph_v3(&second_graph).unwrap();
    let renamed = doriac::metadata_compilation_graph_v3(&renamed_graph).unwrap();
    assert_ne!(first.graph_fingerprint, second.graph_fingerprint);
    assert_eq!(first.tests[0].identity, second.tests[0].identity);
    assert_ne!(first.tests[0].identity, renamed.tests[0].identity);
}

#[test]
fn duplicate_full_names_and_generated_name_collisions_are_rejected() {
    let duplicates = r#"
use Doria\Std\Test\{describe, it};
describe("suite", function (): void { it("case", function (): void {}); });
describe("suite", function (): void { it("case", function (): void {}); });
"#;
    let diagnostics =
        analyze_compilation_graph_for_ide(&graph(duplicates, SourceScope::Development, None))
            .diagnostics;
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "E0709")
            .count(),
        1,
        "{diagnostics:#?}"
    );

    let source = "use Doria\\Std\\Test\\it; it(\"case\", function (): void {});";
    let metadata =
        doriac::metadata_compilation_graph_v3(&graph(source, SourceScope::Development, None))
            .unwrap();
    let generated = &metadata.tests[0]
        .callable
        .as_ref()
        .expect("generated callable")
        .canonical_name;
    let collision = format!("{source}\nfunction {generated}(): void {{}}");
    let diagnostics =
        analyze_compilation_graph_for_ide(&graph(&collision, SourceScope::Development, None))
            .diagnostics;
    assert!(diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "E0711"));
}

#[test]
fn compiler_generated_error_edges_preserve_exact_nominal_facts() {
    let source = r#"
use Doria\Std\Io\{IoError, InvalidUtf8Error};
use Doria\Std\Test\AssertionError;
function io(take IoError $error): void throws IoError { throw $error; }
function utf8(take InvalidUtf8Error $error): void throws InvalidUtf8Error { throw $error; }
function assertion(take AssertionError $error): void throws AssertionError { throw $error; }
function main(): void {}
"#;
    let graph = graph(source, SourceScope::Development, None);
    let analysis = analyze_compilation_graph_for_ide(&graph);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    for name in [
        doriac::compiler_known_io::IO_ERROR,
        doriac::compiler_known_io::INVALID_UTF8_ERROR,
        doriac::compiler_known_test::ASSERTION_ERROR,
    ] {
        let class = analysis
            .semantic_info
            .classes
            .iter()
            .find(|class| class.name == name)
            .unwrap();
        assert!(
            class.implements(doriac::symbols::BuiltinInterface::Error),
            "{name}"
        );
    }
    doriac::lower_compilation_graph_to_mir(&graph)
        .expect("compiler-generated Error edges must retain reporting metadata");
}

#[test]
fn assertion_error_is_an_exact_development_only_compiler_known_type() {
    let source = r#"
use Doria\Std\Test\AssertionError;
function consume(AssertionError $error): void {}
"#;
    let development =
        analyze_compilation_graph_for_ide(&graph(source, SourceScope::Development, None));
    assert!(
        development.diagnostics.is_empty(),
        "{:#?}",
        development.diagnostics
    );

    let main = analyze_compilation_graph_for_ide(&graph(source, SourceScope::Main, None));
    assert_eq!(
        main.diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "E0712")
            .count(),
        1,
        "{:#?}",
        main.diagnostics
    );
}

#[test]
fn generated_dispatcher_executes_behavioral_callable_on_every_enabled_backend() {
    let source = r#"
use Doria\Std\Test\{expect, fail, it};

internal class Token {}

it("dispatches", function (): void {
    expect(42)->toEqual(42);
    let $token = new Token();
    if ($token != $token) { fail("ordinary class identity drifted"); }
    expect($token)->toEqual($token);
    echo "behavioral\n";
});
"#;
    let metadata =
        doriac::metadata_compilation_graph_v3(&graph(source, SourceScope::Development, None))
            .expect("behavioral metadata");
    let callable = &metadata.tests[0]
        .callable
        .as_ref()
        .expect("generated callable")
        .canonical_name;
    let dispatcher = format!("function main(): void {{ {callable}(); }}");

    let debug = doriac::compile_compilation_graph(&dispatcher_graph(
        source,
        &dispatcher,
        CompilerTarget::Debug,
        None,
    ))
    .expect("debug dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = debug else {
        panic!("debug backend must emit text");
    };
    assert!(contents.contains("stdout: behavioral\n"), "{contents}");

    if Command::new(if cfg!(windows) { "cl.exe" } else { "cc" })
        .arg("--version")
        .output()
        .is_ok()
    {
        for profile in [BuildNativeProfile::Fast, BuildNativeProfile::Release] {
            if !profile.native().is_available() {
                continue;
            }
            let native = doriac::compile_compilation_graph(&dispatcher_graph(
                source,
                &dispatcher,
                CompilerTarget::Native,
                Some(profile),
            ))
            .unwrap_or_else(|error| panic!("{profile:?} dispatcher: {error:?}"));
            let output = run_emitted(native);
            assert_eq!(output.status.code(), Some(0), "{profile:?}");
            assert_eq!(output.stdout, b"behavioral\n", "{profile:?}");
            assert!(
                output.stderr.is_empty(),
                "{profile:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    if Command::new("php").arg("--version").output().is_ok() {
        let php = doriac::compile_compilation_graph(&dispatcher_graph(
            source,
            &dispatcher,
            CompilerTarget::Php,
            None,
        ))
        .expect("PHP dispatcher");
        let doriac::backend::BackendOutput::Text { contents, .. } = php else {
            panic!("PHP backend must emit text");
        };
        for forbidden in [
            "PHPUnit",
            "Pest",
            "Reflection",
            "testRegistry",
            "suiteRegistry",
        ] {
            assert!(
                !contents.contains(forbidden),
                "generated PHP contains {forbidden}"
            );
        }
        let path = temporary_path("php");
        fs::write(&path, contents).expect("write PHP");
        let output = Command::new("php").arg(&path).output().expect("run PHP");
        let _ = fs::remove_file(path);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stdout, b"behavioral\n");
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn slice_two_matchers_evaluate_once_in_order_and_execute_on_every_backend() {
    let source = r#"
use Doria\Std\Test\{expect, fail, it};
internal class Token {}
internal enum State { case Ready; case Waiting; }
internal enum Payload { case Number(int $value); case Empty; }

function actual(): int { echo "a"; return 7; }
function expected(): int { echo "e"; return 7; }
function assertPresent(?int $value): void { expect($value)->not->toBeNull(); }
function assertNullableString(?string $value): void {
    expect($value)->toEqual("alpha");
    expect("alpha")->toEqual($value);
}

it("core matcher matrix", function (): void {
    expect(actual())->toEqual(expected());
    expect(7)->not->toEqual(8);
    expect(true)->toBeTrue();
    expect(false)->toBeFalse();
    expect(true)->not->toBeFalse();
    expect(8)->toBeGreaterThan(7);
    expect(8)->toBeGreaterThanOrEqual(8);
    expect(7)->toBeLessThan(8);
    expect(8)->toBeLessThanOrEqual(8);
    expect(3.5)->toBeGreaterThan(3.0);
    expect("alpha")->toContain("ph");
    expect("alpha")->toStartWith("al");
    expect("alpha")->toEndWith("ha");
    expect("")->toBeEmpty();
    expect("alpha")->not->toBeEmpty();
    assertNullableString("alpha");

    ?int $missing = null;
    mixed $mixedNull = null;
    mixed $mixedValue = "value";
    expect(null)->toBeNull();
    expect($missing)->toBeNull();
    assertPresent(1);
    expect($mixedNull)->toBeNull();
    expect($mixedValue)->not->toBeNull();

    expect(State::Ready)->toEqual(State::Ready);
    expect(Payload::Number(42))->toEqual(Payload::Number(42));
    let $token = new Token();
    let $other = new Token();
    expect($token)->toEqual($token);
    expect($token)->not->toEqual($other);
    if ($token != $token) { echo "identity drift"; }
    echo " ok\n";
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"ae ok\n");
}

#[test]
fn a_literal_in_an_expectation_takes_the_type_it_is_compared_with() {
    let source = r#"
use Doria\Std\Test\{expect, it};

function small(): int32 { return Int32::from(42); }
function wide(): uint64 { return 7; }
function half(): float32 { return 0.5; }

it("sized numbers", function (): void {
    expect(small())->toEqual(42);
    expect(small())->toEqual((42));
    expect(small())->not->toEqual(-42);
    expect(42)->toEqual(small());
    expect(small())->toBeGreaterThan(-1);
    expect(50)->toBeGreaterThan(small());
    expect(wide())->toBeLessThanOrEqual(7);
    expect(half())->toEqual(0.5);
    expect(1.5)->toBeGreaterThan(half());

    List<int32> $sizes = [1, 2];
    Dictionary<string, int32> $named = ["one" => 1];
    expect($sizes)->toContain(2);
    expect($named)->toHaveValue(1);
    echo "sized ok\n";
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"sized ok\n");
}

#[test]
fn slice_three_collection_matchers_execute_on_every_backend() {
    let source = r#"
use Doria\Std\Test\{expect, it};

it("collection matcher matrix", function (): void {
    int[] $array = [1, 2, 3];
    List<int> $list = [1, 2, 3];
    Dictionary<string, int> $dictionary = ["one" => 1, "two" => 2];
    Set<int> $set = Set::from([1, 2, 3]);
    SortedDictionary<string, int> $sortedDictionary =
        SortedDictionary::from(["two" => 2, "one" => 1]);
    SortedSet<int> $sortedSet = SortedSet::from([3, 1, 2]);
    PriorityQueue<int> $queue = PriorityQueue::from([3, 1, 2]);
    Deque<int> $deque = Deque::from([1, 2, 3]);
    Bytes $bytes = Bytes::fromArray([1, 2, 3]);

    expect($array)->toHaveCount(3);
    expect($array)->toContain(2);
    expect($list)->not->toBeEmpty();
    expect($list)->toHaveCount(3);
    expect($list)->toContain(3);
    expect($dictionary)->toHaveKey("one");
    expect($dictionary)->toHaveValue(2);
    expect($dictionary)->not->toHaveKey("missing");
    expect($set)->toContain(1);
    expect($sortedDictionary)->toHaveKey("two");
    expect($sortedDictionary)->toHaveValue(1);
    expect($sortedSet)->toContain(2);
    expect($queue)->toContain(1);
    expect($deque)->toContain(3);
    expect($bytes)->toHaveCount(3);

    List<int> $empty = [];
    expect($empty)->toBeEmpty();
    echo "collections ok\n";
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"collections ok\n");
}

#[test]
fn core_contract_matchers_reuse_language_equality_and_collection_lookup() {
    let source = r#"
use Doria\Std\Test\{expect, it};

internal class Key implements Equatable<Key>, Hashable, Comparable<Key>, Cloneable
{
    function __construct(int $value) {}
    function equals(Key $other): bool { return $this->value == $other->value; }
    function hash(): uint64 { return 18446744073709551615; }
    function compare(Key $other): Ordering
    {
        if ($this->value < $other->value) { return Ordering::Less; }
        if ($this->value > $other->value) { return Ordering::Greater; }
        return Ordering::Equal;
    }
    function clone(): self { return new Key($this->value); }
}

it("canonical value operations", function (): void {
    List<Key> $list = [new Key(1), new Key(2)];
    let $set = Set::from($list);
    let $sorted = SortedSet::from($list);
    let $queue = PriorityQueue::from($list);
    Dictionary<Key, Key> $map = [new Key(1) => new Key(2)];
    expect(new Key(1))->toEqual(new Key(1));
    expect(new Key(1))->not->toEqual(new Key(2));
    expect($list)->toContain(new Key(2));
    expect($set)->toContain(new Key(1));
    expect($sorted)->toContain(new Key(2));
    expect($queue)->toContain(new Key(1));
    expect($map)->toHaveKey(new Key(1));
    expect($map)->not->toHaveKey(new Key(3));
    expect($map)->toHaveValue(new Key(2));
    echo "core matchers ok\n";
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"core matchers ok\n");
}

#[test]
fn slice_three_throw_matchers_intercept_checked_errors_exactly() {
    let source = r#"
use Doria\Std\Test\{expect, fail, it};

internal class Failure implements Error
{
    function __construct(string $message) {}
}

internal class OtherFailure implements Error
{
    function __construct(string $message) {}
}

it("throw matcher matrix", function (): void {
    let $throws = function (): string { throw new Failure("boom"); };
    expect($throws)->toThrow(function (Failure $error): void {
        expect($error->message)->toContain("boom");
        echo "inspected ";
    });

    let $returns = fn() => "ok";
    expect($returns)->not->toThrow();

    let $erased = function (): void { throw new OtherFailure("other"); };
    expect($erased)->toThrow(function (Error $error): void {
        expect($error->message)->toContain("other");
        echo "erased ";
    });

    let $assertion = function (): void { fail("inner"); };
    expect($assertion)->toThrow();
    echo "assertion\n";
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"inspected erased assertion\n");
}

#[test]
fn slice_three_throw_matcher_never_converts_panic_to_checked_error() {
    let source = r#"
use Doria\Std\Test\{expect, it};

it("panic remains fatal", function (): void {
    expect(function (): void { panic("fatal"); })->toThrow();
});
"#;
    assert_behavioral_panic_on_every_enabled_backend(source);
}

#[test]
fn slice_three_throw_matchers_use_ordinary_invocation_modes_and_cleanup() {
    let source = r#"
use Doria\Std\Test\{expect, it};

it("invocation modes", function (): void {
    let $readonly = fn() => 42;
    expect($readonly)->not->toThrow();
    expect($readonly)->not->toThrow();

    let writable $flag = false;
    let writable $mutating = function (): void with (writable $flag) { $flag = !$flag; };
    expect($mutating)->not->toThrow();
    expect($mutating)->not->toThrow();
    expect($flag)->toBeFalse();

    let $value = "once-result";
    let $once = function (): string with (take $value) { return $value; };
    expect($once)->not->toThrow();
    echo "modes ok\n";
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"modes ok\n");

    let consumed = r#"
use Doria\Std\Test\expect;
internal class Token {}
function invalid(): void {
    let $token = new Token();
    let $once = function (): Token with (take $token) { return $token; };
    expect($once)->not->toThrow();
    $once();
}
"#;
    let diagnostics =
        analyze_compilation_graph_for_ide(&graph(consumed, SourceScope::Development, None))
            .diagnostics;
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "E0655"),
        "{diagnostics:#?}"
    );
}

#[test]
fn slice_three_once_inspector_cleanup_follows_only_unconsumed_paths() {
    let source = r#"
use Doria\Std\Test\{AssertionError, expect, it};

internal class ExpectedFailure implements Error
{
    function __construct(string $message) {}
}

internal class ActualFailure implements Error
{
    function __construct(string $message) {}
}

internal class Marker
{
    function __construct(string $name) {}

    function __destruct(): void
    {
        try { echo "drop {$this->name}\n"; }
        catch (Doria\Std\Io\IoError) {}
    }
}

it("once inspector cleanup", function (): void {
    let $normal = new Marker("normal");
    try {
        expect(function (): void {})
            ->toThrow(function (ExpectedFailure $error): void with (take $normal) {
                if ($normal != $normal) { echo "unreachable"; }
            });
    } catch (AssertionError) {
        echo "caught normal\n";
    }

    let $wrong = new Marker("wrong");
    try {
        expect(function (): void { throw new ActualFailure("wrong"); })
            ->toThrow(function (ExpectedFailure $error): void with (take $wrong) {
                if ($wrong != $wrong) { echo "unreachable"; }
            });
    } catch (AssertionError) {
        echo "caught wrong\n";
    }
});
"#;
    assert_behavioral_output_on_native_backends(
        source,
        b"drop normal\ncaught normal\ndrop wrong\ncaught wrong\n",
    );
}

#[test]
fn slice_three_failure_facts_match_on_every_backend() {
    let no_error = r#"
use Doria\Std\Test\{expect, it};
it("missing error", function (): void {
    expect(function (): int { return 42; })->toThrow();
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        no_error,
        &[
            "Throws",
            "NoError",
            "No Checked Error",
            "Error",
            "A Checked Error",
            "No Checked Error Was Produced",
        ],
    );

    let wrong_error = r#"
use Doria\Std\Test\{expect, it};
internal class ExpectedFailure implements Error { function __construct(string $message) {} }
internal class ActualFailure implements Error { function __construct(string $message) {} }
it("wrong error", function (): void {
    expect(function (): void { throw new ActualFailure("bad\nmessage"); })
        ->toThrow(function (ExpectedFailure $error): void {});
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        wrong_error,
        &[
            "Throws",
            "ExpectedFailure",
            "ActualFailure",
            "ActualFailure: bad\\nmessage",
            "The Checked Error Type Did Not Match",
        ],
    );

    let quoted_error = r#"
use Doria\Std\Test\{expect, it};
internal class ExpectedFailure implements Error { function __construct(string $message) {} }
internal class ActualFailure implements Error { function __construct(string $message) {} }
it("quoted error", function (): void {
    expect(function (): void { throw new ActualFailure("bad \"quote\""); })
        ->toThrow(function (ExpectedFailure $error): void {});
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        quoted_error,
        &["ActualFailure: bad \\\"quote\\\""],
    );

    let suffix = r#"
use Doria\Std\Test\{expect, it};
it("unaligned suffix", function (): void {
    expect("xabc")->toEndWith("xbc");
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        suffix,
        &["StringEndsWith", "First Differing Grapheme: 0"],
    );

    let negated_error = r#"
use Doria\Std\Test\{expect, it};
internal class Failure implements Error { function __construct(string $message) {} }
it("unexpected error", function (): void {
    expect(function (): void { throw new Failure("boom"); })->not->toThrow();
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        negated_error,
        &[
            "Throws",
            "NoError",
            "No Checked Error",
            "Failure",
            "Failure: boom",
            "A Checked Error Was Produced",
        ],
    );

    let count = r#"
use Doria\Std\Test\{expect, it};
it("wrong count", function (): void {
    List<int> $values = [1, 2, 3];
    expect($values)->toHaveCount(5);
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        count,
        &[
            "CollectionCount",
            "Expected Count: 5",
            "Actual Count: 3",
            "Delta: -2",
        ],
    );

    let bytes = r#"
use Doria\Std\Test\{expect, it};
it("wrong bytes", function (): void {
    expect(Bytes::fromArray([0, 255, 16]))->toEqual(Bytes::fromArray([0, 254, 16]));
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        bytes,
        &[
            "Equal",
            "First Differing Byte: 1",
            "Expected Byte: fe",
            "Actual Byte: ff",
        ],
    );
}

#[test]
fn slice_three_collection_presentations_are_bounded_and_public() {
    let list = r#"
use Doria\Std\Test\{expect, it};
it("list preview", function (): void {
    List<int> $values = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
    expect($values)->toContain(42);
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        list,
        &[
            "CollectionContains",
            "List<int>(count: 10) [0, 1, 2, 3, 4, 5, 6, 7, ...<truncated>]",
            "No Matching Element Was Found",
        ],
    );

    let dictionary = r#"
use Doria\Std\Test\{expect, it};
it("dictionary preview", function (): void {
    Dictionary<string, int> $values = ["one" => 1, "two" => 2];
    expect($values)->toHaveKey("missing");
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        dictionary,
        &[
            "DictionaryHasKey",
            "Dictionary<string, int>(count: 2) {\"one\" => 1, \"two\" => 2}",
            "The Expected Key Was Not Found",
        ],
    );

    let bytes = r#"
use Doria\Std\Test\{expect, it};
it("Bytes preview", function (): void {
    Bytes $values = Bytes::fromArray([0, 255, 16]);
    expect($values)->toHaveCount(4);
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        bytes,
        &["CollectionCount", "Bytes(length: 3, hex: \"00 ff 10\")"],
    );

    let queue = r#"
use Doria\Std\Test\{expect, it};
it("queue opacity", function (): void {
    PriorityQueue<int> $values = PriorityQueue::from([3, 1, 2]);
    expect($values)->toContain(9);
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        queue,
        &[
            "CollectionContains",
            "PriorityQueue<int>(count: 3)",
            "No Matching Element Was Found",
        ],
    );

    let nullable = r#"
use Doria\Std\Test\{expect, it};
it("nullable preview", function (): void {
    List<?int> $values = [null, 0];
    expect($values)->toContain(null);
    expect($values)->toContain(0);
    expect($values)->toContain(7);
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        nullable,
        &["CollectionContains", "List<?int>(count: 2) [null, 0]"],
    );

    let nullable_enum = r#"
use Doria\Std\Test\{expect, it};
internal enum State { case Ready; }
it("nullable enum preview", function (): void {
    List<?State> $values = [State::Ready];
    expect($values)->toBeEmpty();
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        nullable_enum,
        &["CollectionEmpty", "List<?State>(count: 1) [State::Ready]"],
    );

    let enum_keys = r#"
use Doria\Std\Test\{expect, it};
internal enum State { case Ready; case Done; }
it("enum key preview", function (): void {
    writable Dictionary<State, int> $values = [];
    $values[State::Done] = 2;
    $values[State::Ready] = 1;
    expect($values)->toBeEmpty();
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        enum_keys,
        &[
            "CollectionEmpty",
            "Dictionary<State, int>(count: 2) {State::Done => 2, State::Ready => 1}",
        ],
    );

    let opaque = r#"
use Doria\Std\Test\{expect, it};
internal class Product {}
it("opaque preview", function (): void {
    List<Product> $values = [new Product()];
    expect($values)->toBeEmpty();
});
"#;
    assert_behavioral_failure_on_every_enabled_backend(
        opaque,
        &["CollectionEmpty", "List<Product>(count: 1) [<Product>]"],
    );
}

#[test]
fn assertion_errors_are_catchable_and_helpers_need_no_throws_clause() {
    let source = r#"
use Doria\Std\Test\{AssertionError, expect, fail, it};

function helper(): void { fail("caught"); }
function forwarded(): void { helper(); }

it("catch assertion", function (): void {
    try { forwarded(); } catch (AssertionError $error) {
        expect($error->message)->toEqual("caught");
        echo "exact ";
    }
    try { expect(false)->toBeTrue(); } catch (Error) { echo "base\n"; }
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"exact base\n");

    let analysis =
        analyze_compilation_graph_for_ide(&graph(source, SourceScope::Development, None));
    assert!(
        analysis.diagnostics.is_empty(),
        "{:#?}",
        analysis.diagnostics
    );
    let helper_declaration = analysis.authored_sources[TEST_SOURCE]
        .items
        .iter()
        .find_map(|item| match item {
            doriac::ast::Item::Function(function) if function.name == "helper" => {
                Some(function.span)
            }
            _ => None,
        })
        .expect("authored helper declaration");
    let helper = analysis
        .semantic_info
        .callable_effective_checked_effects
        .get(&helper_declaration)
        .expect("helper effect profile");
    assert_eq!(helper.len(), 1);
    assert_eq!(
        doriac::attributes::metadata_type_name(&helper[0]),
        "Doria\\Std\\Test\\AssertionError"
    );
}

#[test]
fn stage34_virtual_dispatch_preserves_test_assertion_effects() {
    let source = r#"
use Doria\Std\Test\{expect, it};

internal open class BaseVerifier
{
    open function verify(): void {}
}

internal class ChildVerifier extends BaseVerifier
{
    override function verify(): void
    {
        expect(true)->toBeTrue();
        echo "verified\n";
    }
}

it("virtual assertion", function (): void {
    BaseVerifier $verifier = new ChildVerifier();
    $verifier->verify();
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"verified\n");
}

#[test]
fn stage34_throw_matchers_accept_error_superclass_inspectors() {
    let source = r#"
use Doria\Std\Test\{expect, it};

internal open class Failure implements Error
{
    function __construct(string $message) {}
}

internal class Missing extends Failure
{
    function __construct() { parent::__construct("missing"); }
}

it("hierarchy throw inspector", function (): void {
    let $throws = function (): void { throw new Missing(); };
    expect($throws)->toThrow(function (Failure $error): void {
        expect($error->message)->toEqual("missing");
        echo "inspected\n";
    });
});
"#;
    assert_behavioral_output_on_every_enabled_backend(source, b"inspected\n");
}

#[test]
fn plain_development_helpers_can_catch_assertion_errors() {
    let source = r#"
use Doria\Std\Test\{AssertionError, fail};

function helper(): void
{
    try { fail("caught"); } catch (AssertionError $error) { echo $error->message; }
}
"#;
    let analysis =
        analyze_compilation_graph_for_ide(&graph(source, SourceScope::Development, None));
    assert!(
        analysis.diagnostics.is_empty(),
        "{:#?}",
        analysis.diagnostics
    );
}

#[test]
fn malformed_expectation_shapes_report_one_root_diagnostic() {
    let cases = [
        ("function f(): void { expect(); }", "E0713"),
        ("function f(): void { expect(1, 2); }", "E0713"),
        ("function f(): void { expect(value: 1); }", "E0713"),
        ("function f(): void { expect(1); }", "E0714"),
        ("function f(): void { expect(1)->not; }", "E0714"),
        ("function f(): void { expect(1)->not(); }", "E0716"),
        (
            "function f(): void { expect(1)->not->not->toEqual(2); }",
            "E0716",
        ),
        (
            "function f(): void { expect(1)->unknownMatcher(); }",
            "E0717",
        ),
        (
            "function f(): void { expect(1)->toEqual(value: 1); }",
            "E0717",
        ),
        ("function f(): void { expect(1)->toEqual(); }", "E0717"),
        (
            "function f(): void { let $value = expect(1)->toEqual(1); }",
            "E0715",
        ),
        (
            "function f(): void { Dictionary<string, int> $values = [\"one\" => 1]; expect($values)->toContain(1); }",
            "E0720",
        ),
        (
            "function f(): void { Bytes $values = Bytes::fromArray([1]); expect($values)->toContain(1); }",
            "E0720",
        ),
        ("function f(): void { expect(1)->toBeNull(); }", "E0720"),
        ("function f(): void { expect(1)->toBeTrue(); }", "E0720"),
    ];
    for (body, expected) in cases {
        let source = format!("use Doria\\Std\\Test\\expect;\n{body}");
        let diagnostics =
            analyze_compilation_graph_for_ide(&graph(&source, SourceScope::Development, None))
                .diagnostics;
        let roots = diagnostics
            .iter()
            .filter(|diagnostic| !diagnostic.is_consequence)
            .collect::<Vec<_>>();
        assert_eq!(roots.len(), 1, "{body}: {diagnostics:#?}");
        assert_eq!(roots[0].code, expected, "{body}: {diagnostics:#?}");
    }
}

#[test]
fn slice_three_expectation_diagnostics_preserve_domain_and_inspector_causes() {
    let prelude = r#"
use Doria\Std\Test\expect;
internal class Failure implements Error { function __construct(string $message) {} }
"#;
    let cases = [
        (
            "function f(): void { Bytes $values = Bytes::fromArray([1]); expect($values)->toContain(1); }",
            "Bytes Does Not Support Membership Expectations",
        ),
        (
            "function f(): void { Dictionary<string, int> $values = [\"one\" => 1]; expect($values)->toContain(1); }",
            "Dictionary Membership Expectation Is Ambiguous",
        ),
        (
            "function f(): void { List<int> $values = [1]; expect($values)->toHaveKey(1); }",
            "Key Expectations Require A Dictionary",
        ),
        (
            "function f(): void { Set<int> $values = Set::from([1]); expect($values)->toHaveValue(1); }",
            "Value Expectations Require A Dictionary",
        ),
        (
            "function f(): void { expect([1])->toHaveCount(\"one\"); }",
            "Collection Count Expectation Requires Int",
        ),
        (
            "function f(): void { expect(1)->toThrow(); }",
            "Error Expectation Requires A Function Value",
        ),
        (
            "function f(): void { expect(function (int $value): void {})->toThrow(); }",
            "Error Expectation Function Must Have No Parameters",
        ),
        (
            "function f(): void { expect(function (): void {})->toThrow(function (): void {}); }",
            "Error Inspector Must Have One Parameter",
        ),
        (
            "function f(): void { expect(function (): void {})->toThrow(function (writable Failure $error): void {}); }",
            "Error Inspector Parameter Must Be Readonly",
        ),
        (
            "function f(): void { expect(function (): void {})->toThrow(function (string $error): void {}); }",
            "Error Inspector Parameter Must Implement Error",
        ),
        (
            "function f(): void { expect(function (): void {})->toThrow(function (Failure $error): int { return 1; }); }",
            "Error Inspector Must Return Void",
        ),
        (
            "function f(): void { expect(function (): void {})->not->toThrow(function (Failure $error): void {}); }",
            "Negated Error Expectation Does Not Accept An Inspector",
        ),
    ];

    for (body, title) in cases {
        let source = format!("{prelude}\n{body}");
        let diagnostics =
            analyze_compilation_graph_for_ide(&graph(&source, SourceScope::Development, None))
                .diagnostics;
        let roots = diagnostics
            .iter()
            .filter(|diagnostic| !diagnostic.is_consequence)
            .collect::<Vec<_>>();
        assert!(
            roots.iter().any(|diagnostic| diagnostic.title == title),
            "{body}: expected {title:?}, got {diagnostics:#?}"
        );
    }
}

#[test]
fn shared_validator_rejects_malformed_assertion_plans_and_descriptors() {
    let source = r#"
use Doria\Std\Test\{expect, it};
it("valid", function (): void { expect(42)->toEqual(42); });
"#;
    let valid = assertion_mir(source);
    doriac::mir_validation::validate_program(&valid).expect("valid assertion MIR");

    let mut shared_edge = valid.clone();
    let plan = assertion_plan_mut(&mut shared_edge);
    plan.failure = plan.success;
    assert_malformed_assertion_mir(&shared_edge, "success and failure blocks must be distinct");

    let mut missing_actual = valid.clone();
    assertion_plan_mut(&mut missing_actual).actual = None;
    assert_malformed_assertion_mir(
        &missing_actual,
        "assertion operand and source type metadata disagree",
    );

    let mut missing_source = valid.clone();
    assertion_plan_mut(&mut missing_source).source_span.source = doriac::source::SourceId(999);
    assert_malformed_assertion_mir(&missing_source, "references a missing source");

    let mut invalid_span = valid.clone();
    assertion_plan_mut(&mut invalid_span).source_span.end = usize::MAX;
    assert_malformed_assertion_mir(&invalid_span, "invalid source span");

    let mut main_source = valid.clone();
    let source_id = assertion_plan_mut(&mut main_source).source_span.source;
    main_source
        .sources
        .iter_mut()
        .find(|source| source.id == source_id)
        .expect("assertion source")
        .scope = SourceScope::Main;
    assert_malformed_assertion_mir(&main_source, "non-development source");

    let mut missing_assertion_descriptor = valid.clone();
    let descriptor = assertion_plan_mut(&mut missing_assertion_descriptor).descriptor;
    missing_assertion_descriptor.error_descriptors[descriptor.0].assertion = None;
    assert_malformed_assertion_mir(
        &missing_assertion_descriptor,
        "does not use the compiler-known AssertionError descriptor",
    );

    let mut reordered_facts = valid.clone();
    let descriptor = assertion_plan_mut(&mut reordered_facts).descriptor;
    reordered_facts.error_descriptors[descriptor.0]
        .assertion
        .as_mut()
        .expect("assertion descriptor")
        .fact_properties
        .swap(0, 1);
    assert_malformed_assertion_mir(&reordered_facts, "invalid fact projection at slot 0");

    let fail_source = r#"
use Doria\Std\Test\{fail, it};
it("valid", function (): void { fail("stop"); });
"#;
    let mut negated_fail = assertion_mir(fail_source);
    assertion_plan_mut(&mut negated_fail).negated = true;
    assert_malformed_assertion_mir(
        &negated_fail,
        "fail assertion plan has incompatible operands",
    );

    let list_source = r#"
use Doria\Std\Test\{expect, it};
it("valid", function (): void { List<int> $values = [1]; expect($values)->toContain(1); });
"#;
    let mut dictionary_matcher_on_list = assertion_mir(list_source);
    assertion_plan_mut(&mut dictionary_matcher_on_list).matcher =
        doriac::assertions::AssertionMatcher::DictionaryHasKey;
    assert_malformed_assertion_mir(
        &dictionary_matcher_on_list,
        "dictionary key assertion requires a dictionary collection",
    );

    let bytes_source = r#"
use Doria\Std\Test\{expect, it};
it("valid", function (): void {
    Bytes $values = Bytes::fromArray([1]);
    expect($values)->toHaveCount(1);
});
"#;
    let mut membership_on_bytes = assertion_mir(bytes_source);
    assertion_plan_mut(&mut membership_on_bytes).matcher =
        doriac::assertions::AssertionMatcher::CollectionContains;
    assert_malformed_assertion_mir(
        &membership_on_bytes,
        "collection membership assertion uses an unsupported collection family",
    );

    let mut invalid_count_operand = assertion_mir(bytes_source);
    let actual = assertion_plan_mut(&mut invalid_count_operand)
        .actual
        .expect("count assertion actual");
    assertion_plan_mut(&mut invalid_count_operand).expected = Some(actual);
    assert_malformed_assertion_mir(
        &invalid_count_operand,
        "collection count assertion requires exact int operand",
    );

    let throw_source = r#"
use Doria\Std\Test\{expect, it};
internal class Failure implements Error { function __construct(string $message) {} }
it("valid", function (): void {
    expect(function (): void { throw new Failure("stop"); })
        ->toThrow(function (Failure $error): void {});
});
"#;
    let mut negated_throw_with_inspector = assertion_mir(throw_source);
    assertion_plan_mut(&mut negated_throw_with_inspector).negated = true;
    assert_malformed_assertion_mir(
        &negated_throw_with_inspector,
        "negated throw assertion cannot carry an inspector",
    );
}

#[test]
fn escaping_assertion_uses_the_strict_v4_outcome_on_every_enabled_backend() {
    let source = r#"
use Doria\Std\Test\it;
use Doria\Std\Test\expect;
it("reports", function (): void {
    expect("alpha")->not->toContain("ph");
});
"#;
    let metadata =
        doriac::metadata_compilation_graph_v3(&graph(source, SourceScope::Development, None))
            .expect("behavioral metadata");
    let callable = &metadata.tests[0]
        .callable
        .as_ref()
        .expect("generated callable")
        .canonical_name;
    let dispatcher = format!("function main(): void {{ {callable}(); }}");

    let debug = doriac::compile_compilation_graph(&dispatcher_graph(
        source,
        &dispatcher,
        CompilerTarget::Debug,
        None,
    ))
    .expect("debug dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = debug else {
        panic!("debug backend must emit text");
    };
    assert!(
        contents.contains("Error[R1001]: Assertion Failed"),
        "{contents}"
    );
    assert!(contents.contains("Expected\n  \"ph\""), "{contents}");
    assert!(contents.contains("Actual\n  \"alpha\""), "{contents}");

    let assert_v4 = |payload: &[u8]| {
        assert!(payload.starts_with(b"DORIAO4\0\x04\0"), "{payload:?}");
        for value in [
            b"Doria\\Std\\Test\\AssertionError".as_slice(),
            b"StringContains".as_slice(),
            b"string".as_slice(),
            b"\"alpha\"".as_slice(),
            b"\"ph\"".as_slice(),
        ] {
            assert!(
                payload.windows(value.len()).any(|window| window == value),
                "missing {:?} in {payload:?}",
                String::from_utf8_lossy(value)
            );
        }
    };

    if Command::new(if cfg!(windows) { "cl.exe" } else { "cc" })
        .arg("--version")
        .output()
        .is_ok()
    {
        for profile in [BuildNativeProfile::Fast, BuildNativeProfile::Release] {
            if !profile.native().is_available() {
                continue;
            }
            let native = doriac::compile_compilation_graph(&dispatcher_graph(
                source,
                &dispatcher,
                CompilerTarget::Native,
                Some(profile),
            ))
            .unwrap_or_else(|error| panic!("{profile:?} dispatcher: {error:?}"));
            let (output, payload) = run_emitted_with_assertion_outcome(native);
            assert_eq!(output.status.code(), Some(70), "{profile:?}");
            assert!(output.stderr.is_empty(), "{profile:?}");
            assert_v4(&payload);
        }
    }

    if Command::new("php").arg("--version").output().is_ok() {
        let php = doriac::compile_compilation_graph(&dispatcher_graph(
            source,
            &dispatcher,
            CompilerTarget::Php,
            None,
        ))
        .expect("PHP dispatcher");
        let doriac::backend::BackendOutput::Text { contents, .. } = php else {
            panic!("PHP backend must emit text");
        };
        let path = temporary_path("php");
        let outcome = temporary_path("outcome");
        fs::write(&path, contents).expect("write PHP");
        let output = Command::new("php")
            .env("DORIA_RUNTIME_OUTCOME_V3", &outcome)
            .env("DORIA_RUNTIME_OUTCOME_V4", &outcome)
            .arg(&path)
            .output()
            .expect("run PHP");
        let payload = fs::read(&outcome).unwrap_or_else(|error| {
            panic!(
                "PHP assertion outcome: {error}; status={:?}; stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(outcome);
        assert_eq!(output.status.code(), Some(70));
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_v4(&payload);
    }
}

#[test]
fn uint64_assertions_preserve_order_and_failure_presentation() {
    assert_behavioral_output_on_every_enabled_backend(
        r#"
use Doria\Std\Test\{expect, it};
it("unsigned order", function (): void {
    uint64 $maximum = 18446744073709551615;
    uint64 $high = 9223372036854775808;
    uint64 $zero = 0;
    expect($maximum)->toBeGreaterThan($high);
    expect($maximum)->toBeGreaterThanOrEqual($maximum);
    expect($zero)->toBeLessThan($high);
    expect($high)->toBeLessThanOrEqual($maximum);
    expect($high)->not->toBeLessThan($zero);
    echo "unsigned\n";
});
"#,
        b"unsigned\n",
    );
    for assertion in [
        "expect($maximum)->toEqual($zero);",
        "List<uint64> $actual = [$maximum]; expect($actual)->toContain($zero);",
    ] {
        let source = format!(
            r#"
use Doria\Std\Test\{{expect, it}};
it("unsigned presentation", function (): void {{
    uint64 $maximum = 18446744073709551615;
    uint64 $zero = 0;
    {assertion}
}});
"#
        );
        assert_behavioral_failure_on_every_enabled_backend(&source, &["18446744073709551615"]);
    }
}

#[test]
fn failed_string_equality_reports_a_grapheme_aware_v4_difference() {
    let source = r#"
use Doria\Std\Test\{expect, it};
it("unicode difference", function (): void {
    expect("Café")->toEqual("Café");
});
"#;
    let dispatcher = first_behavioral_dispatcher(source);
    let difference = b"First Differing Grapheme: 3";

    let debug = doriac::compile_compilation_graph(&dispatcher_graph(
        source,
        &dispatcher,
        CompilerTarget::Debug,
        None,
    ))
    .expect("debug difference dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = debug else {
        panic!("debug backend must emit text");
    };
    assert!(
        contents.contains("First Differing Grapheme: 3"),
        "{contents}"
    );

    if Command::new(if cfg!(windows) { "cl.exe" } else { "cc" })
        .arg("--version")
        .output()
        .is_ok()
    {
        for profile in [BuildNativeProfile::Fast, BuildNativeProfile::Release] {
            if !profile.native().is_available() {
                continue;
            }
            let native = doriac::compile_compilation_graph(&dispatcher_graph(
                source,
                &dispatcher,
                CompilerTarget::Native,
                Some(profile),
            ))
            .unwrap_or_else(|error| panic!("{profile:?} difference dispatcher: {error:?}"));
            let (output, payload) = run_emitted_with_assertion_outcome(native);
            assert_eq!(output.status.code(), Some(70), "{profile:?}");
            assert!(output.stderr.is_empty(), "{profile:?}");
            assert!(
                payload
                    .windows(difference.len())
                    .any(|window| window == difference),
                "{profile:?}: {payload:?}"
            );
        }
    }

    if Command::new("php").arg("--version").output().is_ok() {
        let php = doriac::compile_compilation_graph(&dispatcher_graph(
            source,
            &dispatcher,
            CompilerTarget::Php,
            None,
        ))
        .expect("PHP difference dispatcher");
        let doriac::backend::BackendOutput::Text { contents, .. } = php else {
            panic!("PHP backend must emit text");
        };
        let path = temporary_path("php");
        let outcome = temporary_path("outcome");
        fs::write(&path, contents).expect("write PHP difference dispatcher");
        let output = Command::new("php")
            .env("DORIA_RUNTIME_OUTCOME_V4", &outcome)
            .arg(&path)
            .output()
            .expect("run PHP difference dispatcher");
        let payload = fs::read(&outcome).expect("PHP difference outcome");
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(outcome);
        assert_eq!(
            output.status.code(),
            Some(70),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            payload
                .windows(difference.len())
                .any(|window| window == difference),
            "{payload:?}"
        );
    }
}

#[test]
fn php_assertion_outcomes_preserve_enum_cases_and_reject_oversized_records() {
    if Command::new("php").arg("--version").output().is_err() {
        return;
    }

    let enum_source = r#"
use Doria\Std\Test\{expect, it};
internal enum State { case Ready; case Waiting; }
it("enum facts", function (): void { expect(State::Ready)->toEqual(State::Waiting); });
"#;
    let dispatcher = first_behavioral_dispatcher(enum_source);
    let php = doriac::compile_compilation_graph(&dispatcher_graph(
        enum_source,
        &dispatcher,
        CompilerTarget::Php,
        None,
    ))
    .expect("PHP enum assertion dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = php else {
        panic!("PHP backend must emit text");
    };
    let path = temporary_path("php");
    let outcome = temporary_path("outcome");
    fs::write(&path, contents).expect("write PHP enum assertion");
    let output = Command::new("php")
        .env("DORIA_RUNTIME_OUTCOME_V4", &outcome)
        .arg(&path)
        .output()
        .expect("run PHP enum assertion");
    let payload = fs::read(&outcome).expect("PHP enum assertion outcome");
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(&outcome);
    assert_eq!(output.status.code(), Some(70));
    for presentation in [b"State::Ready".as_slice(), b"State::Waiting".as_slice()] {
        assert!(
            payload
                .windows(presentation.len())
                .any(|window| window == presentation),
            "missing enum presentation {:?} in {payload:?}",
            String::from_utf8_lossy(presentation)
        );
    }

    let message = "x".repeat(64 * 1024 + 1);
    let oversized_source = format!(
        "use Doria\\Std\\Test\\{{fail, it}};\nit(\"oversized\", function (): void {{ fail(\"{message}\"); }});\n"
    );
    let dispatcher = first_behavioral_dispatcher(&oversized_source);
    let php = doriac::compile_compilation_graph(&dispatcher_graph(
        &oversized_source,
        &dispatcher,
        CompilerTarget::Php,
        None,
    ))
    .expect("PHP oversized assertion dispatcher");
    let doriac::backend::BackendOutput::Text { contents, .. } = php else {
        panic!("PHP backend must emit text");
    };
    let path = temporary_path("php");
    let outcome = temporary_path("outcome");
    fs::write(&path, contents).expect("write oversized PHP assertion");
    let output = Command::new("php")
        .env("DORIA_RUNTIME_OUTCOME_V4", &outcome)
        .arg(&path)
        .output()
        .expect("run oversized PHP assertion");
    let _ = fs::remove_file(&path);
    let published = fs::read(&outcome).ok();
    let _ = fs::remove_file(&outcome);
    assert_eq!(output.status.code(), Some(70));
    // The harness reserves an empty outcome file; rejection must publish no bytes.
    assert_eq!(
        published.as_deref(),
        Some(b"".as_slice()),
        "oversized V4 record was published"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Error[R1001]: Assertion Failed"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
