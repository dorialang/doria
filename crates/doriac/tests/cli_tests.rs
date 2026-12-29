use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;

#[test]
fn development_launcher_keeps_bundled_runtime_enabled() {
    let launcher = include_str!("../../../bin/doriac");
    assert!(
        !launcher.contains("--no-default-features"),
        "the development launcher must keep doriac's bundled-runtime default enabled"
    );
}

#[test]
fn explain_prints_an_entry_lists_the_catalogue_and_names_what_is_wrong() {
    let entry = Command::new(doriac_bin())
        .args(["explain", "e0782"])
        .output()
        .expect("doriac binary should run");
    assert_success("explain", entry.clone());
    let text = String::from_utf8(entry.stdout).expect("explain output should be UTF-8");
    assert!(
        text.starts_with("E0782: Null-Coalescing Operand Is Never Null\n\nWhy\n"),
        "{text}"
    );
    for part in [
        "\nFix\n",
        "\nExample\n",
        "https://docs.dorialang.org/v2026.3.1/diagnostics/e0782",
    ] {
        assert!(text.contains(part), "{part:?} missing from {text}");
    }

    let export = Command::new(doriac_bin())
        .args(["explain", "--all", "--format", "json"])
        .output()
        .expect("doriac binary should run");
    assert_success("explain --all --format json", export.clone());
    let document: serde_json::Value =
        serde_json::from_slice(&export.stdout).expect("the export should be JSON");
    assert_eq!(document["schemaVersion"], 1);
    assert!(document["entries"]
        .as_array()
        .is_some_and(|entries| entries.iter().any(|entry| entry["code"] == "E0782")));
    assert!(document["codesWithoutEntry"].is_array());

    for (arguments, expected) in [
        (
            vec!["explain", "Z9999"],
            "`Z9999` is not a Doria diagnostic code",
        ),
        (vec!["explain"], "`doriac explain` needs a code"),
        (vec!["explain", "E0782", "--all"], "takes a code or `--all`"),
        (
            vec!["explain", "E0782", "--format", "yaml"],
            "unknown explain format `yaml`",
        ),
    ] {
        let output = Command::new(doriac_bin())
            .args(&arguments)
            .output()
            .expect("doriac binary should run");
        assert!(!output.status.success(), "{arguments:?} should fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{arguments:?}: {stderr}");
        assert!(
            stderr.contains("doriac explain"),
            "{arguments:?} should say what to run: {stderr}"
        );
    }
}

#[test]
fn commands_describe_themselves_and_take_options_in_any_order() {
    for command in ["check", "ast", "hir", "mir", "metadata", "compile", "run"] {
        for arguments in [
            vec![command, "--help"],
            vec![command, "missing.doria", "-h"],
        ] {
            let output = Command::new(doriac_bin())
                .args(&arguments)
                .output()
                .expect("doriac binary should run");
            assert_success(command, output.clone());
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(text.starts_with("USAGE:\n    doriac "), "{text}");
            assert!(text.contains(command), "{text}");
        }
        let output = Command::new(doriac_bin())
            .args([command, "missing.doria", "--fast"])
            .output()
            .expect("doriac binary should run");
        assert_failure_contains(
            command,
            output,
            &format!("unknown {command} option `--fast`\n\nUsage:\n    doriac "),
        );
    }

    let directory = temp_dir_path("doriac_option_order");
    fs::create_dir_all(&directory).expect("temp dir should be created");
    let source = directory.join("main.doria");
    let out = directory.join("main.php");
    fs::write(&source, "function main(): void { echo 1; }\n").expect("source should be written");
    let output = Command::new(doriac_bin())
        .args(["compile", "--target", "php", "--out"])
        .args([&out, &source])
        .output()
        .expect("doriac binary should run");
    assert_success("compile with options first", output);
    assert!(out.is_file());
    fs::remove_dir_all(&directory).expect("temp dir should be removed");
}

#[test]
fn a_reader_may_close_the_output_early() {
    let directory = temp_dir_path("doriac_closed_output");
    fs::create_dir_all(&directory).expect("temp dir should be created");
    let source = directory.join("main.doria");
    fs::write(&source, "function main(): void { echo 1; }\n").expect("source should be written");
    let mut child = Command::new(doriac_bin())
        .arg("hir")
        .arg(&source)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("doriac binary should run");
    drop(child.stdout.take());
    let output = child.wait_with_output().expect("doriac should finish");
    assert_success("hir with a closed reader", output.clone());
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    fs::remove_dir_all(&directory).expect("temp dir should be removed");
}

#[test]
fn version_uses_canonical_toolchain_calver() {
    let output = Command::new(doriac_bin())
        .arg("--version")
        .output()
        .expect("doriac binary should run");

    assert_success("version", output.clone());
    assert_eq!(
        String::from_utf8(output.stdout).expect("version output should be UTF-8"),
        "doriac 2026.03.1-canary\n"
    );
}

#[test]
fn version_json_exposes_the_baton_compiler_contract() {
    let output = Command::new(doriac_bin())
        .args(["--version", "--json"])
        .output()
        .expect("doriac binary should run");

    assert_success("JSON version", output.clone());
    let identity: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("version output should be valid JSON");
    assert_eq!(identity["schema"], 1);
    assert_eq!(identity["component"], "doriac");
    assert_eq!(identity["toolchainVersion"], "2026.03.1-canary");
    assert_eq!(
        identity["target"],
        format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
    );
    let commit = identity["commit"]
        .as_str()
        .expect("compiler commit should be a string");
    assert_eq!(commit, doriac::BUILD_COMMIT);
    let (digest, length) = commit
        .strip_prefix("dev-")
        .map_or((commit, 40), |digest| (digest, 64));
    assert_eq!(
        digest.len(),
        length,
        "compiler source identity should be a Git SHA or development fingerprint"
    );
    assert!(
        digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "compiler source identity digest should be hexadecimal"
    );
}

#[test]
fn metadata_command_is_deterministic_for_standalone_and_build_plan_inputs() {
    let temp_dir = temp_dir_path("stage32-metadata");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    let source = r#"#[Attribute]
class Route { function __construct(string $path) {} }
#[Route(path: "/")]
#[Test]
function main(): void {}
"#;
    fs::write(temp_dir.join("main.doria"), source).expect("source should be writable");

    let standalone = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "main.doria"])
        .output()
        .expect("doriac metadata should run");
    assert_success("standalone metadata", standalone.clone());
    assert!(standalone.stderr.is_empty());
    let standalone_json: serde_json::Value =
        serde_json::from_slice(&standalone.stdout).expect("standalone metadata should be JSON");
    assert_eq!(standalone_json["schemaVersion"], 1);
    assert_eq!(standalone_json["applications"].as_array().unwrap().len(), 2);
    let standalone_text =
        String::from_utf8(standalone.stdout.clone()).expect("metadata should be UTF-8");
    assert_json_keys_in_order(
        &standalone_text,
        &[
            "schemaVersion",
            "edition",
            "compilerRevision",
            "graphFingerprint",
            "selectedTarget",
            "packages",
            "sources",
            "attributeClasses",
            "applications",
        ],
    );

    let explicit_schema_1 = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "main.doria", "--schema-version", "1"])
        .output()
        .expect("explicit schema-1 metadata should run");
    assert_success("explicit schema-1 metadata", explicit_schema_1.clone());
    assert_eq!(
        explicit_schema_1.stdout, standalone.stdout,
        "the default metadata protocol must remain byte-identical to explicit schema 1"
    );

    let schema_2 = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "main.doria", "--schema-version", "2"])
        .output()
        .expect("schema-2 metadata should run");
    assert_success("schema-2 metadata", schema_2.clone());
    let schema_2_json: serde_json::Value =
        serde_json::from_slice(&schema_2.stdout).expect("schema-2 metadata should be JSON");
    assert_eq!(schema_2_json["schemaVersion"], 2);
    assert_eq!(schema_2_json["callables"].as_array().unwrap().len(), 2);

    let schema_3 = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "main.doria", "--schema-version", "3"])
        .output()
        .expect("schema-3 metadata should run");
    assert_success("schema-3 metadata", schema_3.clone());
    let schema_3_json: serde_json::Value =
        serde_json::from_slice(&schema_3.stdout).expect("schema-3 metadata should be JSON");
    assert_eq!(schema_3_json["schemaVersion"], 3);
    assert!(schema_3_json["testSuites"].as_array().unwrap().is_empty());
    let schema_3_tests = schema_3_json["tests"].as_array().unwrap();
    assert_eq!(schema_3_tests.len(), 1);
    assert_eq!(schema_3_tests[0]["origin"], "attribute");
    assert_eq!(schema_3_tests[0]["displayName"], "main");

    let schema_4 = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "main.doria", "--schema-version", "4"])
        .output()
        .expect("schema-4 metadata should run");
    assert_success("schema-4 metadata", schema_4.clone());
    let mut schema_4_json: serde_json::Value =
        serde_json::from_slice(&schema_4.stdout).expect("schema-4 metadata should be JSON");
    assert_eq!(schema_4_json["schemaVersion"], 4);
    let unsafe_forms = schema_4_json
        .as_object_mut()
        .unwrap()
        .remove("unsafeForms")
        .expect("schema 4 lists the unsafe forms");
    assert_eq!(unsafe_forms, serde_json::json!([]));
    schema_4_json["schemaVersion"] = 3.into();
    assert_eq!(schema_4_json, schema_3_json, "schema 4 only adds a field");

    let unknown_schema = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "main.doria", "--schema-version", "5"])
        .output()
        .expect("unsupported schema invocation should run");
    assert!(!unknown_schema.status.success());
    assert!(String::from_utf8_lossy(&unknown_schema.stderr)
        .contains("unsupported metadata schema version `5`"));

    let plan = serde_json::json!({
        "schemaVersion": 1,
        "edition": "2026",
        "rootPackage": "acme/application",
        "selectedTarget": {
            "package": "acme/application",
            "name": "application",
            "kind": "binary",
            "entrySource": "acme/application:main.doria",
            "activeScopes": ["main"]
        },
        "packages": [{
            "identity": "acme/application",
            "root": ".",
            "namespaceMappings": [{
                "prefix": "",
                "path": "",
                "scope": "main",
                "generatedFor": null
            }],
            "sources": [{
                "identity": "acme/application:main.doria",
                "path": "main.doria",
                "scope": "main",
                "origin": "entry",
                "generatedFor": null
            }],
            "dependencies": []
        }],
        "compiler": {
            "target": "native",
            "nativeProfile": "fast",
            "targetTriple": null
        }
    });
    fs::write(
        temp_dir.join("plan.json"),
        serde_json::to_vec_pretty(&plan).unwrap(),
    )
    .expect("build plan should be writable");
    let build_plan = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "--build-plan", "plan.json"])
        .output()
        .expect("build-plan metadata should run");
    assert_success("build-plan metadata", build_plan.clone());
    assert!(build_plan.stderr.is_empty());
    let build_plan_json: serde_json::Value =
        serde_json::from_slice(&build_plan.stdout).expect("build-plan metadata should be JSON");
    assert_eq!(build_plan_json["selectedTarget"]["kind"], "binary");
    assert_eq!(build_plan_json["applications"].as_array().unwrap().len(), 2);

    fs::write(
        temp_dir.join("main.doria"),
        "#[Missing] function main(): void {}",
    )
    .expect("invalid source should be writable");
    let invalid = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["metadata", "--build-plan", "plan.json"])
        .output()
        .expect("invalid metadata invocation should run");
    assert!(!invalid.status.success());
    assert!(
        invalid.stdout.is_empty(),
        "blocking diagnostics emit no JSON"
    );
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("E0686"));

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn check_json_exposes_static_identity_fix_ranges() {
    let temp_dir = temp_dir_path("check-json-static-fix");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    let source = "class Foo { static int $prop = 1; function read(): int { return Foo::$prop; } }";
    fs::write(temp_dir.join("main.doria"), source).expect("source should be writable");

    let output = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("check")
        .arg("main.doria")
        .arg("--json")
        .output()
        .expect("doriac binary should run");
    assert!(!output.status.success());
    assert!(
        output.stderr.is_empty(),
        "structured diagnostics must not be mixed with stderr"
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("check --json stdout should be valid JSON");
    assert_eq!(envelope["schemaVersion"], 1);
    let diagnostic = envelope["diagnostics"]
        .as_array()
        .and_then(|diagnostics| diagnostics.iter().find(|item| item["code"] == "E0494"))
        .expect("E0494 JSON diagnostic");
    let dollar = source.rfind("$prop").expect("access sigil");
    assert_eq!(diagnostic["fixes"][0]["applicability"], "machineApplicable");
    assert_eq!(diagnostic["fixes"][0]["edits"][0]["span"]["start"], dollar);
    assert_eq!(
        diagnostic["fixes"][0]["edits"][0]["span"]["end"],
        dollar + 1
    );
    assert_eq!(diagnostic["fixes"][0]["edits"][0]["replacement"], "");

    let late_static_source = "class Foo { static function create(): int { return 1; } function read(): int { return static::create(); } }";
    fs::write(temp_dir.join("main.doria"), late_static_source)
        .expect("late-static source should be writable");
    let late_static_output = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("check")
        .arg("main.doria")
        .arg("--json")
        .output()
        .expect("doriac binary should run");
    assert!(!late_static_output.status.success());
    let envelope: serde_json::Value = serde_json::from_slice(&late_static_output.stdout)
        .expect("late-static check --json stdout should be valid JSON");
    let diagnostic = envelope["diagnostics"]
        .as_array()
        .and_then(|diagnostics| diagnostics.iter().find(|item| item["code"] == "E0495"))
        .expect("E0495 JSON diagnostic");
    let qualifier = late_static_source
        .rfind("static::")
        .expect("late-static qualifier");
    assert_eq!(
        diagnostic["fixes"][0]["edits"][0]["span"]["start"],
        qualifier
    );
    assert_eq!(
        diagnostic["fixes"][0]["edits"][0]["span"]["end"],
        qualifier + 6
    );
    assert_eq!(diagnostic["fixes"][0]["edits"][0]["replacement"], "self");

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn diagnostic_formats_have_stable_channels_and_color_rules() {
    let temp_dir = temp_dir_path("diagnostic-formats");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(temp_dir.join("main.doria"), "function main(): void { § }")
        .expect("source should be writable");

    let human = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args([
            "check",
            "main.doria",
            "--diagnostic-format",
            "human",
            "--diagnostic-color",
            "never",
        ])
        .output()
        .expect("doriac binary should run");
    assert!(!human.status.success());
    let human = String::from_utf8(human.stderr).expect("human diagnostics should be UTF-8");
    assert!(human.starts_with("Error[L0001]: Unexpected Character"));
    assert!(human.contains("\nWhy\n"));
    assert!(human.contains("Compilation Failed:"));
    assert!(!human.contains("\u{1b}["));

    let concise = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["check", "main.doria", "--diagnostic-format", "concise"])
        .output()
        .expect("doriac binary should run");
    assert!(!concise.status.success());
    let concise = String::from_utf8(concise.stderr).expect("concise diagnostics should be UTF-8");
    assert!(concise.starts_with("main.doria:1:"));
    assert!(!concise.contains("\n   |"));

    let colored = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["check", "main.doria", "--diagnostic-color", "always"])
        .output()
        .expect("doriac binary should run");
    assert!(String::from_utf8_lossy(&colored.stderr).contains("\u{1b}[31;1mError[L0001]"));

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn run_keeps_program_output_separate_from_the_structured_runtime_outcome() {
    let temp_dir = temp_dir_path("runtime-outcome-separation");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        r#"function main(): void throws Doria\Std\Io\IoError
{
    echo "stdout before panic\n";
    write_stderr("Panic: forged\nStack Trace:\n");
    panic("user message");
}
"#,
    )
    .expect("source should be writable");

    let output = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args([
            "run",
            "main.doria",
            "--diagnostic-format",
            "human",
            "--diagnostic-color",
            "never",
        ])
        .output()
        .expect("doriac binary should run");

    assert_eq!(output.status.code(), Some(101));
    assert_eq!(
        String::from_utf8(output.stdout).expect("program stdout should be UTF-8"),
        "stdout before panic\n"
    );
    let stderr = String::from_utf8(output.stderr).expect("program stderr should be UTF-8");
    assert!(stderr.starts_with("Panic: forged\nStack Trace:\n"));
    assert_eq!(stderr.matches("Panic[P1000]: Program Panicked").count(), 1);
    assert!(stderr.contains("\nWhere\n"));
    assert!(stderr.contains("\nNote\nuser message\n"));
    assert!(stderr.contains("\nCall Path\n"));
    assert!(stderr.ends_with("Process Exited With Status 101\n"));
    assert!(!stderr.contains("Compilation Failed"));

    let _ = fs::remove_dir_all(temp_dir);
}

/// A warning (E0646, an unused closure capture) never stops a command:
/// `check`, `compile`, `run`, `metadata` and `hir` succeed with status 0 and
/// report the warning, and an error beside it still fails.
#[test]
fn warnings_are_reported_without_stopping_any_command() {
    let temp_dir = temp_dir_path("warnings-do-not-stop");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        r#"function main(): void
{
    let $value = 1;
    let $unused = fn() with ($value) => 1;
    echo "ran\n";
}
"#,
    )
    .expect("source should be writable");
    let run = |arguments: &[&str]| {
        Command::new(doriac_bin())
            .current_dir(&temp_dir)
            .args(arguments)
            .args(["--diagnostic-color", "never"])
            .output()
            .expect("doriac binary should run")
    };

    let check = run(&["check", "main.doria"]);
    assert_success("check with a warning", check.clone());
    assert_eq!(String::from_utf8_lossy(&check.stdout), "OK\n");
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(stderr.contains("E0646"), "{stderr}");
    assert!(
        stderr.contains("Compilation Completed With Warnings"),
        "{stderr}"
    );

    let json = run(&["check", "main.doria", "--diagnostic-format", "json"]);
    assert_success("check json with a warning", json.clone());
    let document: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("check json is one envelope");
    let reported = document["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert_eq!(reported.len(), 1, "{document}");
    assert_eq!(reported[0]["code"], "E0646");
    assert_eq!(reported[0]["severity"], "warning");

    let concise = run(&["check", "main.doria", "--diagnostic-format", "concise"]);
    assert_success("check concise with a warning", concise.clone());
    assert!(String::from_utf8_lossy(&concise.stderr).contains("E0646"));

    let compile = run(&["compile", "main.doria", "--out", "main-bin"]);
    assert_success("compile with a warning", compile.clone());
    assert!(String::from_utf8_lossy(&compile.stderr).contains("E0646"));
    assert!(temp_dir.join("main-bin").exists());

    let executed = run(&["run", "main.doria"]);
    assert_success("run with a warning", executed.clone());
    assert_eq!(String::from_utf8_lossy(&executed.stdout), "ran\n");
    assert!(String::from_utf8_lossy(&executed.stderr).contains("E0646"));

    let metadata = run(&["metadata", "main.doria"]);
    assert_success("metadata with a warning", metadata.clone());
    let document: serde_json::Value =
        serde_json::from_slice(&metadata.stdout).expect("metadata stays one JSON document");
    assert_eq!(document["schemaVersion"], 1);
    assert!(String::from_utf8_lossy(&metadata.stderr).contains("E0646"));

    let hir = run(&["hir", "main.doria"]);
    assert_success("hir with a warning", hir.clone());

    fs::write(
        temp_dir.join("broken.doria"),
        r#"function main(): void
{
    let $value = 1;
    let $unused = fn() with ($value) => 1;
    let int $wrong = "text";
}
"#,
    )
    .expect("source should be writable");
    for arguments in [
        vec!["check", "broken.doria"],
        vec!["compile", "broken.doria", "--out", "broken-bin"],
        vec!["run", "broken.doria"],
    ] {
        let output = run(&arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Compilation Failed"),
            "{arguments:?}: {stderr}"
        );
    }

    let _ = fs::remove_dir_all(temp_dir);
}

/// A panic raised inside a compiler-known module is reported at the user's
/// call: `new Position(1, -2)` panics in the Term module, and the report
/// names line 3 of `main.doria`. Each native profile is held to it.
fn compiler_known_panic_is_reported_at_the_call(profile_arguments: &[&str]) {
    let temp_dir = temp_dir_path(&format!("compiler-known-panic-{}", profile_arguments.len()));
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        "function main(): void\n{\n    let $at = new Doria\\Std\\Term\\Position(1, -2);\n    echo $at->row;\n}\n",
    )
    .expect("source should be writable");
    let mut arguments = vec!["run", "main.doria"];
    arguments.extend_from_slice(profile_arguments);
    arguments.extend([
        "--diagnostic-format",
        "concise",
        "--diagnostic-color",
        "never",
    ]);
    let output = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(&arguments)
        .output()
        .expect("doriac binary should run");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert_eq!(output.status.code(), Some(101), "{stderr}");
    assert!(
        stderr.starts_with("main.doria:3:15: Panic["),
        "{profile_arguments:?}: {stderr}"
    );
    assert!(!stderr.contains("compiler-known"), "{stderr}");
    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn a_compiler_known_panic_is_reported_at_the_call_in_native_output() {
    compiler_known_panic_is_reported_at_the_call(&[]);
}

#[cfg(feature = "llvm-backend")]
#[test]
fn a_compiler_known_panic_is_reported_at_the_call_in_release_output() {
    if !host_linker_is_available() {
        return;
    }
    compiler_known_panic_is_reported_at_the_call(&["--release"]);
}

#[test]
fn run_runtime_outcome_honours_concise_and_json_formats() {
    let temp_dir = temp_dir_path("runtime-outcome-formats");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        "function main(): void throws Doria\\Std\\Io\\IoError\n{\n    echo String::padStart(\"Doria\", 8, \"\");\n}\n",
    )
    .expect("source should be writable");

    let concise = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args([
            "run",
            "main.doria",
            "--diagnostic-format",
            "concise",
            "--diagnostic-color",
            "never",
        ])
        .output()
        .expect("doriac binary should run");
    assert_eq!(concise.status.code(), Some(101));
    assert!(concise.stdout.is_empty());
    let concise_stderr = String::from_utf8(concise.stderr).expect("concise stderr should be UTF-8");
    assert_eq!(
        concise_stderr,
        "main.doria:3:39: Panic[P1203]: String Padding Text Cannot Be Empty (status 101)\n"
    );

    let json = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args([
            "run",
            "main.doria",
            "--diagnostic-format",
            "json",
            "--diagnostic-color",
            "never",
        ])
        .output()
        .expect("doriac binary should run");
    assert_eq!(json.status.code(), Some(101));
    assert!(json.stderr.is_empty(), "JSON diagnostics belong on stdout");
    let envelope: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("runtime JSON should be valid JSON");
    assert_eq!(envelope["schemaVersion"], 1);
    assert_eq!(envelope["diagnostics"][0]["kind"], "runtimePanic");
    assert_eq!(envelope["diagnostics"][0]["code"], "P1203");
    assert_eq!(
        envelope["diagnostics"][0]["runtimeOutcome"]["processStatus"],
        101
    );
    assert_eq!(
        envelope["diagnostics"][0]["runtimeOutcome"]["terminationBehavior"],
        "abortWithoutCleanup"
    );
    assert_eq!(
        envelope["diagnostics"][0]["runtimeOutcome"]["facts"][0]["name"],
        "operation"
    );
    assert_eq!(
        envelope["diagnostics"][0]["runtimeOutcome"]["facts"][0]["value"],
        "padStart"
    );

    fs::write(
        temp_dir.join("main.doria"),
        "function main(): int\n{\n    return 126;\n}\n",
    )
    .expect("source should be writable");
    let invalid_status = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["run", "main.doria", "--diagnostic-format", "json"])
        .output()
        .expect("doriac binary should run");
    assert_eq!(invalid_status.status.code(), Some(101));
    assert!(invalid_status.stderr.is_empty());
    let envelope: serde_json::Value =
        serde_json::from_slice(&invalid_status.stdout).expect("runtime JSON should be valid JSON");
    assert_eq!(envelope["diagnostics"][0]["code"], "P1111");
    assert_eq!(
        envelope["diagnostics"][0]["runtimeOutcome"]["facts"][0]["name"],
        "status"
    );
    assert_eq!(
        envelope["diagnostics"][0]["runtimeOutcome"]["facts"][0]["value"],
        126
    );

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn compile_defaults_to_native_executable() {
    if !host_linker_is_available() {
        eprintln!(
            "native CLI default test unavailable: host linker `{}` was not found",
            host_linker()
        );
        return;
    }

    let temp_dir = temp_dir_path("native-default");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        r#"
function main(): int
{
    return 42;
}
"#,
    )
    .expect("source file should be writable");

    let compile = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("compile")
        .arg("main.doria")
        .output()
        .expect("doriac binary should run");

    assert_success("native default compile", compile);

    let output_path = temp_dir.join(native_output_name("main"));
    assert!(output_path.exists(), "native executable should exist");

    let run = doriac::native_process::spawn(&mut Command::new(&output_path))
        .and_then(|mut child| child.wait())
        .expect("native executable should run");
    assert_eq!(run.code(), Some(42));

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn compile_php_target_defaults_to_php_output() {
    let temp_dir = temp_dir_path("php-default");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        r#"
function main(): void throws Doria\Std\Io\IoError
{
    echo "Hello from Doria\n";
}
"#,
    )
    .expect("source file should be writable");

    let compile = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("compile")
        .arg("main.doria")
        .arg("--target")
        .arg("php")
        .output()
        .expect("doriac binary should run");

    assert_success("php default compile", compile);

    let output_path = temp_dir.join("main.php");
    assert!(output_path.exists(), "PHP output should exist");

    let php = fs::read_to_string(&output_path).expect("PHP output should be readable");
    assert!(php.starts_with("<?php"));

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn run_compiles_source_to_native_and_returns_program_status() {
    if !host_linker_is_available() {
        eprintln!(
            "native CLI run test unavailable: host linker `{}` was not found",
            host_linker()
        );
        return;
    }

    let temp_dir = temp_dir_path("native-run");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        r#"
function main(): int
{
    echo "ran once\n";
    return 42;
}
"#,
    )
    .expect("source file should be writable");

    let run = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("run")
        .arg("main.doria")
        .output()
        .expect("doriac binary should run");

    assert_status("native run", &run, 42);
    assert_eq!(run.stdout, b"ran once\n");
    assert!(run.stderr.is_empty(), "{run:?}");

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn run_forwards_program_arguments_after_the_separator() {
    if !host_linker_is_available() {
        eprintln!(
            "native CLI argument test unavailable: host linker `{}` was not found",
            host_linker()
        );
        return;
    }

    let temp_dir = temp_dir_path("native-run-arguments");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        "function main(List<string> $args): int { return $args->count; }",
    )
    .expect("source file should be writable");

    let run = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("run")
        .arg("main.doria")
        .arg("--")
        .arg("--looks-like-an-option")
        .arg("two words")
        .output()
        .expect("doriac binary should launch the generated program");

    assert_status("native arguments", &run, 2);

    let _ = fs::remove_dir_all(temp_dir);
}

#[cfg(unix)]
#[test]
fn run_preserves_non_utf8_program_arguments_for_the_runtime() {
    if !host_linker_is_available() {
        eprintln!(
            "native CLI argument test unavailable: host linker `{}` was not found",
            host_linker()
        );
        return;
    }

    let temp_dir = temp_dir_path("native-run-non-utf8-argument");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    for source in [
        "function main(): void {}",
        "function main(List<string> $args): void {}",
    ] {
        fs::write(temp_dir.join("main.doria"), source).expect("source file should be writable");

        let run = Command::new(doriac_bin())
            .current_dir(&temp_dir)
            .arg("run")
            .arg("main.doria")
            .arg("--")
            .arg(OsString::from_vec(vec![0xff]))
            .output()
            .expect("doriac binary should launch the generated program");

        assert_status(source, &run, 101);
        assert!(
            String::from_utf8_lossy(&run.stderr)
                .contains("Panic[P1410]: Program Argument Is Not Valid UTF-8"),
            "the generated Doria runtime should reject the argument for `{source}`: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn run_rejects_binary_input_with_source_hint() {
    let temp_dir = temp_dir_path("run-binary-input");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(temp_dir.join("main"), [0, 159, 146, 150])
        .expect("binary-like file should be writable");

    let run = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("run")
        .arg("main")
        .output()
        .expect("doriac binary should run");

    assert_failure_contains("binary run input", run, "expects a `.doria` source file");

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn release_rejects_non_native_targets() {
    for target in ["php", "debug", "wasm"] {
        let output = Command::new(doriac_bin())
            .arg("compile")
            .arg("missing.doria")
            .arg("--target")
            .arg(target)
            .arg("--release")
            .output()
            .expect("doriac binary should run");
        assert_failure_contains(
            &format!("release {target} target"),
            output,
            "--release is only valid for the native target",
        );
    }
}

#[cfg(not(feature = "llvm-backend"))]
#[test]
fn release_never_falls_back_when_llvm_support_is_disabled() {
    let temp_dir = temp_dir_path("release-disabled");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        "function main(): int { return 42; }",
    )
    .expect("source file should be writable");

    for command in ["compile", "run"] {
        let output = Command::new(doriac_bin())
            .current_dir(&temp_dir)
            .arg(command)
            .arg("main.doria")
            .arg("--release")
            .output()
            .expect("doriac binary should run");
        assert_failure_contains(
            &format!("{command} without LLVM support"),
            output,
            "LLVM release support is not available in this doriac build",
        );
    }
    let _ = fs::remove_dir_all(temp_dir);
}

#[cfg(feature = "llvm-backend")]
#[test]
fn release_compile_and_run_use_the_enabled_llvm_profile() {
    if !host_linker_is_available() {
        return;
    }
    let temp_dir = temp_dir_path("release-enabled");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    fs::write(
        temp_dir.join("main.doria"),
        "function main(): int { return 42; }",
    )
    .expect("source file should be writable");

    let compile = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("compile")
        .arg("main.doria")
        .arg("--release")
        .arg("--out")
        .arg(native_output_name("release-main"))
        .output()
        .expect("doriac binary should run");
    assert_success("LLVM release compile", compile);

    let run = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("run")
        .arg("main.doria")
        .arg("--release")
        .output()
        .expect("doriac binary should run");
    assert_status("LLVM release run", &run, 42);
    let _ = fs::remove_dir_all(temp_dir);
}

/// A program large enough that its machine code comes from several objects.
/// Its functions share texts and a static property, and call each other across
/// the program.
#[cfg(feature = "llvm-backend")]
fn program_of_many_functions(functions: usize) -> String {
    let mut source = String::from(
        "class Shared { static writable int $calls = 0; static string $label = \"shared\"; }\n",
    );
    for index in 0..functions {
        source.push_str(&format!(
            r#"
function work{index}(List<string> $names, int $depth): int
{{
    Shared::calls += 1;
    let writable $total = {index};
    foreach ($names as string $name) {{
        let $line = "{{$name}} {{$total}} {{Shared::label}}";
        if (String::contains($line, "missing")) {{ return 0; }}
        $total = ($total * 31 + $line->byteLength) % 1000003;
    }}
    if ($depth > 0) {{ $total += work{}($names, $depth - 1); }}
    return $total;
}}
"#,
            (index * 7 + 3) % functions
        ));
    }
    source.push_str("function main(): void\n{\n    let $names = [\"a\", \"bc\", \"def\"];\n    let writable $sum = 0;\n");
    for index in 0..functions {
        source.push_str(&format!(
            "    $sum = ($sum + work{index}($names, 3)) % 1000003;\n"
        ));
    }
    source.push_str("    echo \"{$sum} {Shared::calls}\\n\";\n}\n");
    source
}

#[cfg(feature = "llvm-backend")]
#[test]
fn a_large_optimized_program_links_from_several_objects_and_runs() {
    if !host_linker_is_available() {
        return;
    }
    let temp_dir = temp_dir_path("release-large");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    let source = program_of_many_functions(80);
    fs::write(temp_dir.join("main.doria"), &source).expect("source file should be writable");
    let program = doriac::lower_source_to_mir("main.doria", &*source).unwrap();
    let expected = doriac::mir_interpreter::interpret(&program).unwrap().stdout;

    let mut executables = Vec::new();
    for name in ["first", "second"] {
        let executable = temp_dir.join(name).join(native_output_name("large"));
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        let compile = Command::new(doriac_bin())
            .current_dir(&temp_dir)
            .args(["compile", "main.doria", "--release", "--out"])
            .arg(&executable)
            .output()
            .expect("doriac binary should run");
        assert_success("large LLVM release compile", compile);
        let run = Command::new(&executable)
            .output()
            .expect("the program should run");
        assert_eq!(run.stdout, expected);
        assert!(run.status.success());
        executables.push(fs::read(&executable).unwrap());
    }
    assert!(
        executables[0] == executables[1],
        "the same program gave two different executables"
    );
    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn compile_rejects_inferred_native_output_that_would_overwrite_input() {
    let temp_dir = temp_dir_path("native-overwrite-guard");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");

    let source = r#"
function main(): int
{
    return 0;
}
"#;
    let input_name = native_output_name("main");
    fs::write(temp_dir.join(&input_name), source).expect("source file should be writable");

    let compile = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("compile")
        .arg(&input_name)
        .output()
        .expect("doriac binary should run");

    assert_failure_contains(
        "native inferred output overwrite guard",
        compile,
        "would overwrite input",
    );

    let preserved =
        fs::read_to_string(temp_dir.join(&input_name)).expect("source file should remain readable");
    assert_eq!(preserved, source);

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn compile_rejects_inferred_php_output_that_would_overwrite_input() {
    let temp_dir = temp_dir_path("php-overwrite-guard");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");

    let source = r#"
echo "Hello from Doria\n";
"#;
    fs::write(temp_dir.join("main.php"), source).expect("source file should be writable");

    let compile = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .arg("compile")
        .arg("main.php")
        .arg("--target")
        .arg("php")
        .output()
        .expect("doriac binary should run");

    assert_failure_contains(
        "php inferred output overwrite guard",
        compile,
        "would overwrite input",
    );

    let preserved =
        fs::read_to_string(temp_dir.join("main.php")).expect("source file should remain readable");
    assert_eq!(preserved, source);

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn compile_rejects_explicit_output_that_would_overwrite_input() {
    let temp_dir = temp_dir_path("explicit-overwrite-guard");
    fs::create_dir_all(&temp_dir).expect("temp directory should be created");
    let source = "function main(): void {}\n";
    fs::write(temp_dir.join("main.doria"), source).expect("source file should be writable");

    let compile = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["compile", "main.doria", "--out", "main.doria"])
        .output()
        .expect("doriac binary should run");
    assert_failure_contains(
        "explicit output overwrite guard",
        compile,
        "would overwrite input",
    );
    assert_eq!(
        fs::read_to_string(temp_dir.join("main.doria")).expect("preserved source"),
        source
    );
    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn build_plan_compiler_settings_cannot_be_overridden_even_with_default_values() {
    let target = Command::new(doriac_bin())
        .args([
            "compile",
            "--build-plan",
            "missing-plan.json",
            "--target",
            "native",
        ])
        .output()
        .expect("doriac binary should run");
    assert_failure_contains(
        "build-plan target override",
        target,
        "cannot override compiler settings from a build plan",
    );

    let release = Command::new(doriac_bin())
        .args(["compile", "--build-plan", "missing-plan.json", "--release"])
        .output()
        .expect("doriac binary should run");
    assert_failure_contains(
        "build-plan profile override",
        release,
        "cannot override compiler settings from a build plan",
    );
}

#[test]
fn build_plan_cli_checks_dumps_compiles_and_runs_one_graph() {
    let temp_dir = temp_dir_path("build-plan-cli");
    write_build_plan_fixture(&temp_dir, "function main(): int { return answer(); }");
    let plan_path = temp_dir.join("plan.json");
    assert!(plan_path.is_file());

    for command in ["check", "ast", "hir", "mir"] {
        let output = Command::new(doriac_bin())
            .current_dir(&temp_dir)
            .args([command, "--build-plan", "plan.json"])
            .output()
            .expect("doriac build-plan command should run");
        assert_success(&format!("build-plan {command}"), output);
    }

    let output_path = native_output_name("application");
    let compile = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args([
            "compile",
            "--build-plan",
            "plan.json",
            "--out",
            &output_path,
        ])
        .output()
        .expect("doriac build-plan compile should run");
    assert_success("build-plan compile", compile);
    assert!(temp_dir.join(&output_path).is_file());

    let run = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["run", "--build-plan", "plan.json"])
        .output()
        .expect("doriac build-plan run should run");
    assert_eq!(run.status.code(), Some(42), "{run:?}");

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn build_plan_compile_never_overwrites_plan_or_source_inputs() {
    let temp_dir = temp_dir_path("build-plan-overwrite-guard");
    write_build_plan_fixture(&temp_dir, "function main(): int { return answer(); }");

    for protected in ["plan.json", "helpers.doria"] {
        let before = fs::read(temp_dir.join(protected)).expect("protected input is readable");
        let output = Command::new(doriac_bin())
            .current_dir(&temp_dir)
            .args(["compile", "--build-plan", "plan.json", "--out", protected])
            .output()
            .expect("doriac build-plan compile should run");
        assert_failure_contains(
            "build-plan overwrite guard",
            output,
            "would overwrite input",
        );
        assert_eq!(
            fs::read(temp_dir.join(protected)).expect("protected input remains readable"),
            before
        );
    }

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn build_plan_load_failures_render_the_authored_source() {
    let temp_dir = temp_dir_path("build-plan-source-diagnostic");
    write_build_plan_fixture(&temp_dir, "function main(: int { return 0; }");

    let output = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["check", "--build-plan", "plan.json"])
        .output()
        .expect("doriac build-plan check should run");
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("diagnostic output should be UTF-8");
    assert!(
        stderr.contains("acme/application:main.doria · line 1"),
        "{stderr}"
    );
    assert!(stderr.contains("function main(: int"), "{stderr}");

    let _ = fs::remove_dir_all(temp_dir);
}

#[test]
fn build_plan_structure_failures_render_the_plan_source() {
    let temp_dir = temp_dir_path("build-plan-structure-diagnostic");
    write_build_plan_fixture(
        &temp_dir,
        "include \"included.doria\"; function main(): int { return answer(); }",
    );
    fs::write(
        temp_dir.join("included.doria"),
        "function answer(): int { return 42; }",
    )
    .expect("included source should be writable");
    let plan_path = temp_dir.join("plan.json");
    let mut plan: serde_json::Value =
        serde_json::from_slice(&fs::read(&plan_path).expect("build plan should be readable"))
            .expect("build plan should be valid JSON");
    plan["packages"][0]["sources"][1]["identity"] =
        serde_json::Value::String("acme/application:included.doria".to_string());
    fs::write(
        &plan_path,
        serde_json::to_vec_pretty(&plan).expect("serialize plan"),
    )
    .expect("build plan should be writable");

    let output = Command::new(doriac_bin())
        .current_dir(&temp_dir)
        .args(["check", "--build-plan", "plan.json"])
        .output()
        .expect("doriac build-plan check should run");
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("diagnostic output should be UTF-8");
    assert!(stderr.contains("plan.json · line 1"), "{stderr}");
    assert!(
        stderr.contains("already assigned to a different canonical file"),
        "{stderr}"
    );

    let _ = fs::remove_dir_all(temp_dir);
}

fn write_build_plan_fixture(temp_dir: &PathBuf, main_source: &str) {
    fs::create_dir_all(temp_dir).expect("temp directory should be created");
    fs::write(temp_dir.join("main.doria"), main_source).expect("entry source should be writable");
    fs::write(
        temp_dir.join("helpers.doria"),
        "function answer(): int { return 42; }",
    )
    .expect("helper source should be writable");
    let plan_path = temp_dir.join("plan.json");
    let plan = serde_json::json!({
        "schemaVersion": 1,
        "edition": "2026",
        "rootPackage": "acme/application",
        "selectedTarget": {
            "package": "acme/application",
            "name": "application",
            "kind": "binary",
            "entrySource": "acme/application:main.doria",
            "activeScopes": ["main"]
        },
        "packages": [{
            "identity": "acme/application",
            "root": ".",
            "namespaceMappings": [{"prefix": "", "path": "", "scope": "main"}],
            "sources": [
                {
                    "identity": "acme/application:main.doria",
                    "path": "main.doria",
                    "scope": "main",
                    "origin": "entry"
                },
                {
                    "identity": "acme/application:helpers.doria",
                    "path": "helpers.doria",
                    "scope": "main",
                    "origin": "explicit"
                }
            ],
            "dependencies": []
        }],
        "compiler": {"target": "native", "nativeProfile": "fast", "targetTriple": null}
    });
    fs::write(
        &plan_path,
        serde_json::to_vec_pretty(&plan).expect("serialize plan"),
    )
    .expect("plan should be writable");
}

#[test]
fn a_machine_without_a_linker_is_told_how_to_install_one() {
    let directory = temp_dir_path("no-linker");
    fs::create_dir_all(&directory).unwrap();
    let source = directory.join("main.doria");
    fs::write(&source, "function main(): void { echo 1; }\n").unwrap();
    let nowhere = directory.join("nowhere");
    let compile = |format: &str, linker: Option<&PathBuf>| {
        let mut command = Command::new(doriac_bin());
        command
            .args(["compile", "--diagnostic-format", format])
            .arg(&source)
            .arg("--out")
            .arg(directory.join("main"))
            .env_remove("CC");
        match linker {
            Some(linker) => command.env("CC", linker),
            // Windows also finds the Build Tools without the path.
            None => command.env("PATH", &nowhere),
        };
        let output = command.output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap() + &String::from_utf8(output.stdout).unwrap()
    };

    let chosen = compile("human", Some(&nowhere));
    assert!(
        chosen.contains("Error[B0001]: Linker Could Not Be Started"),
        "{chosen}"
    );
    assert!(chosen.contains("`CC`"), "{chosen}");

    if cfg!(target_os = "linux") {
        let missing = compile("human", None);
        assert!(
            missing.contains("Error[B0001]: Linker Could Not Be Started"),
            "{missing}"
        );
        assert!(
            missing.contains("sudo apt-get install gcc libc6-dev"),
            "{missing}"
        );
        assert!(compile("json", None).contains("failed to run `cc`"));
    }
    fs::remove_dir_all(directory).unwrap();
}

fn doriac_bin() -> &'static str {
    env!("CARGO_BIN_EXE_doriac")
}

fn assert_success(label: &str, output: Output) {
    assert_status(label, &output, 0);
}

fn assert_status(label: &str, output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{label} failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure_contains(label: &str, output: Output, expected: &str) {
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        panic!("{label} unexpectedly succeeded\nstdout:\n{stdout}");
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(expected),
        "{label}: expected stderr containing `{expected}`, got `{stderr}`"
    );
}

fn assert_json_keys_in_order(document: &str, keys: &[&str]) {
    let mut offset = 0;
    for key in keys {
        let needle = format!("\"{key}\":");
        let position = document[offset..]
            .find(&needle)
            .unwrap_or_else(|| panic!("metadata JSON is missing key `{key}` after byte {offset}"));
        offset += position + needle.len();
    }
}

fn temp_dir_path(stem: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();

    std::env::temp_dir().join(format!("doriac-cli-{stem}-{}-{nanos}", std::process::id()))
}

fn native_output_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

fn host_linker_is_available() -> bool {
    let linker = host_linker();
    let mut command = Command::new(&linker);
    if cfg!(windows) {
        command.arg("/?");
    } else {
        command.arg("--version");
    }
    command.output().is_ok()
}

fn host_linker() -> String {
    std::env::var("CC").unwrap_or_else(|_| default_linker().to_string())
}

fn default_linker() -> &'static str {
    if cfg!(windows) {
        "cl.exe"
    } else {
        "cc"
    }
}
