//! Stage 40 linking (Decision 0148 sections 18 to 21, amended 2026-11-20):
//! typed link inputs per logical library from build-plan schema 2 and the
//! direct flags, the missing-input diagnostic, and native links that use
//! them.

#[path = "common/execution_directory.rs"]
mod execution_directory;

use doriac::backend::{BackendOutput, NativeProfile};
use doriac::c_layout::{CTarget, TargetArchitecture, TargetOperatingSystem};
use doriac::native_link::{NativeLinking, WindowsSubsystem};
use execution_directory::ExecutionDirectory;
use std::path::Path;
use std::process::{Command, Stdio};

/// `cbrt` from the logical library `math`: libm on Linux and macOS, the
/// Universal CRT on Windows. C libraries may round it differently.
const CBRT: &str = r#"
use Doria\Std\Ffi\Library;

#[Library("math")]
extern "C"
{
    /** @safety Any value. */
    function cbrt(float64 $value): float64;
}

function main(): void
{
    echo unsafe(cbrt(27.0)) > 2.9;
}
"#;

const MATH_LIBRARY: &str = if cfg!(windows) { "ucrt" } else { "m" };

fn program(source: &str) -> doriac::mir::Program {
    doriac::lower_source_to_mir("linking.doria", source.to_string())
        .unwrap_or_else(|diagnostics| panic!("the program should build: {diagnostics:#?}"))
}

fn linking(flags: &[(&str, String)]) -> NativeLinking {
    let mut linking = NativeLinking::default();
    for (flag, value) in flags {
        linking
            .apply_flag(flag, value, Path::new("."))
            .unwrap_or_else(|error| panic!("{flag} {value}: {error}"));
    }
    linking.finish_flags().unwrap();
    linking
}

fn executable_name() -> &'static str {
    if cfg!(windows) {
        "program.exe"
    } else {
        "program"
    }
}

/// The compiler's launch policy retries a program that another test's fork
/// still holds open for writing.
fn run(executable: &Path) -> std::process::Output {
    doriac::native_process::spawn(
        Command::new(executable)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .and_then(|child| child.wait_with_output())
    .unwrap_or_else(|error| panic!("{}: {error}", executable.display()))
}

/// A shared library supplies `cbrt`, so no copy inside the artifact answers.
fn assert_cbrt_is_imported(artifact: &Path) {
    use cranelift_object::object::{File, Object};
    let bytes = std::fs::read(artifact).unwrap();
    let file = File::parse(bytes.as_slice()).unwrap();
    let imports = file.imports().unwrap();
    assert!(
        imports
            .iter()
            .any(|import| matches!(import.name(), b"cbrt" | b"_cbrt")),
        "{}: {imports:?}",
        artifact.display()
    );
}

#[test]
fn a_companion_calls_the_c_library_it_names() {
    let mir = program(CBRT);
    let linking = linking(&[("--link-library", format!("math={MATH_LIBRARY}"))]);
    for profile in NativeProfile::AVAILABLE {
        let directory = ExecutionDirectory::new();
        let published = doriac::native_companion::publish(
            &mir,
            *profile,
            &linking,
            directory.path(),
            "program",
        )
        .unwrap_or_else(|error| panic!("{profile:?}: {error:?}"));
        assert_cbrt_is_imported(&published.library);
    }
}

/// Linkers may write the output's temporary name or the time of the link into
/// a file. Neither may reach a program or its companion.
#[test]
fn a_program_links_to_the_same_bytes_each_time() {
    let plain = program("function main(): void { echo \"hello\"; }");
    let foreign = program(CBRT);
    let linking = linking(&[("--link-library", format!("math={MATH_LIBRARY}"))]);
    let build = || {
        let mut files = Vec::new();
        for profile in NativeProfile::AVAILABLE {
            for (name, mir) in [("plain", &plain), ("foreign", &foreign)] {
                let executable =
                    doriac::codegen_native::generate_linked_executable(mir, *profile, &linking)
                        .unwrap_or_else(|error| panic!("{name} {profile:?}: {error:?}"));
                files.push((format!("{name} {profile:?}"), executable.bytes));
            }
            let directory = ExecutionDirectory::new();
            let published = doriac::native_companion::publish(
                &foreign,
                *profile,
                &linking,
                directory.path(),
                "program",
            )
            .unwrap_or_else(|error| panic!("{profile:?}: {error:?}"));
            files.push((
                format!("companion {profile:?}"),
                std::fs::read(published.library).unwrap(),
            ));
        }
        files
    };
    let first = build();
    // Windows files record the time in whole seconds.
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    for ((name, first), (_, second)) in first.iter().zip(build()) {
        assert!(*first == second, "{name}: the two links differ");
    }
}

#[test]
fn a_native_library_links_from_its_flags_and_publishes_its_runtime_files() {
    let mir = program(CBRT);
    for profile in NativeProfile::AVAILABLE {
        let directory = ExecutionDirectory::new();
        let inputs = directory.path().join("inputs");
        std::fs::create_dir(&inputs).unwrap();
        let notice = inputs.join("notice.txt");
        std::fs::write(&notice, "runtime file").unwrap();
        let linking = linking(&[
            ("--link-library", format!("math={MATH_LIBRARY}")),
            ("--runtime-file", format!("math={}", notice.display())),
        ]);
        let executable =
            doriac::codegen_native::generate_linked_executable(&mir, *profile, &linking)
                .unwrap_or_else(|error| panic!("{profile:?}: {error:?}"));
        assert_eq!(executable.runtime_files, vec![notice.clone()]);
        let out = directory.path().join("bin").join(executable_name());
        doriac::backend::publish_output(
            &out,
            BackendOutput::Executable {
                extension: String::new(),
                bytes: executable.bytes,
                runtime_files: executable.runtime_files,
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(directory.path().join("bin").join("notice.txt")).unwrap(),
            "runtime file"
        );
        assert_cbrt_is_imported(&out);
        let output = run(&out);
        assert_eq!(output.status.code(), Some(0), "{profile:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "true",
            "{profile:?}"
        );
    }
}

#[test]
fn a_library_without_link_inputs_names_the_manifest_entry_and_the_flag() {
    let mir = program(CBRT);
    let error = doriac::codegen_native::generate_linked_executable(
        &mir,
        NativeProfile::Fast,
        &NativeLinking::default(),
    )
    .expect_err("`math` has no link input");
    let diagnostics = error.diagnostics.expect("structured diagnostics");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.code, "E0804");
    assert_eq!(diagnostic.title, "Native Library Has No Link Input");
    assert!(
        diagnostic.message.contains("`math`"),
        "{}",
        diagnostic.message
    );
    let help = diagnostic.helps.join("\n");
    assert!(help.contains("[native-libraries.math]"), "{help}");
    assert!(help.contains("--link-library math=<library>"), "{help}");
    assert_eq!(
        &CBRT[diagnostic.span.start..diagnostic.span.end]
            .split('(')
            .next(),
        &Some("function cbrt"),
        "the diagnostic points at the binding"
    );

    // A library no emitted code references needs no input.
    let unused = linking(&[("--link-library", "zlib=z".to_string())]);
    let without_math = program("function main(): void { echo 1; }");
    assert!(unused.resolve(&without_math, CTarget::host()).is_ok());
}

fn target(operating_system: TargetOperatingSystem) -> CTarget {
    CTarget {
        operating_system,
        architecture: TargetArchitecture::X64,
    }
}

#[test]
fn inputs_a_target_cannot_use_are_reported_where_the_library_is_used() {
    let mir = program(CBRT);
    let framework = linking(&[("--link-framework", "math=Accelerate".to_string())]);
    let diagnostics = framework
        .resolve(&mir, target(TargetOperatingSystem::Linux))
        .expect_err("frameworks exist only on macOS");
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code, diagnostic.title.as_str()))
            .collect::<Vec<_>>(),
        [("E0805", "Frameworks Link Only On macOS")]
    );
    assert!(framework
        .resolve(&mir, target(TargetOperatingSystem::MacOs))
        .is_ok());

    let directory = ExecutionDirectory::new();
    let missing = linking(&[
        ("--link-library", "math=m".to_string()),
        (
            "--runtime-file",
            format!("math={}", directory.path().join("absent.dll").display()),
        ),
    ]);
    let diagnostics = missing.resolve(&mir, CTarget::host()).unwrap_err();
    assert_eq!(diagnostics[0].title, "Runtime File Was Not Found");

    // ld64 cannot prefer an archive, so a static library on macOS links by
    // the file a search path holds.
    let static_math = linking(&[
        ("--link-library", "math=static:m".to_string()),
        (
            "--link-search",
            format!("math={}", directory.path().display()),
        ),
    ]);
    let diagnostics = static_math
        .resolve(&mir, target(TargetOperatingSystem::MacOs))
        .unwrap_err();
    assert_eq!(diagnostics[0].title, "Static Library Was Not Found");
    std::fs::write(directory.path().join("libm.a"), "").unwrap();
    let plan = static_math
        .resolve(&mir, target(TargetOperatingSystem::MacOs))
        .unwrap();
    assert!(plan.items.contains(&doriac::native_link::LinkItem::File(
        directory.path().join("libm.a")
    )));

    let gui = linking(&[
        ("--link-library", "math=m".to_string()),
        ("--windows-subsystem", "gui".to_string()),
    ]);
    // Decision 0148 section 21: a GUI program's absent standard streams
    // are the null device, so the subsystem links.
    let plan = gui
        .resolve(&mir, target(TargetOperatingSystem::Windows))
        .expect("the GUI subsystem links");
    assert_eq!(plan.windows_subsystem, WindowsSubsystem::Gui);
    assert!(gui
        .resolve(&mir, target(TargetOperatingSystem::Linux))
        .is_ok());
}

/// A schema-2 plan whose one package names `math` in `nativeLibraries`
/// with a package-relative search path.
fn schema_2_plan(native_libraries: &str, unsafe_policy: &str) -> String {
    schema_2_plan_for_profile(native_libraries, unsafe_policy, NativeProfile::Fast)
}

/// [`schema_2_plan`] building with `profile`.
fn schema_2_plan_for_profile(
    native_libraries: &str,
    unsafe_policy: &str,
    profile: NativeProfile,
) -> String {
    let profile = match profile {
        NativeProfile::Fast => "fast",
        NativeProfile::Release => "release",
    };
    format!(
        r#"{{
  "schemaVersion": 2,
  "edition": "2026",
  "rootPackage": "acme/linking",
  "selectedTarget": {{
    "package": "acme/linking",
    "name": "linking",
    "kind": "binary",
    "entrySource": "acme/linking:src/main.doria",
    "activeScopes": ["main"],
    "windowsSubsystem": "console"
  }},
  "packages": [
    {{
      "identity": "acme/linking",
      "root": ".",
      "namespaceMappings": [
        {{ "prefix": "", "path": "src/", "scope": "main" }}
      ],
      "sources": [
        {{
          "identity": "acme/linking:src/main.doria",
          "path": "src/main.doria",
          "scope": "main",
          "origin": "entry"
        }}
      ],
      "nativeLibraries": {native_libraries},
      "unsafePolicy": "{unsafe_policy}"
    }}
  ],
  "compiler": {{
    "target": "native",
    "nativeProfile": "{profile}",
    "targetTriple": null
  }}
}}"#
    )
}

fn math_libraries() -> String {
    format!(
        r#"[
        {{
          "name": "math",
          "link": "dynamic",
          "inputs": [
            {{ "kind": "searchPath", "path": "native/lib" }},
            {{ "kind": "library", "name": "{MATH_LIBRARY}" }}
          ]
        }}
      ]"#
    )
}

fn plan_errors(text: &str) -> Vec<String> {
    doriac::build_plan::parse_build_plan("plan.json", text)
        .expect_err("the plan is invalid")
        .into_iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect()
}

#[test]
fn build_plan_schema_2_carries_typed_link_inputs_and_keeps_schema_1() {
    let text = schema_2_plan(&math_libraries(), "allow");
    let plan = doriac::build_plan::parse_build_plan("plan.json", &text).unwrap();
    assert_eq!(plan.packages[0].native_libraries[0].name, "math");
    let encoded = doriac::build_plan::encode_build_plan(&plan).unwrap();
    assert_eq!(
        doriac::build_plan::parse_build_plan("plan.json", &encoded).unwrap(),
        plan
    );

    let schema_1 = text.replace("\"schemaVersion\": 2", "\"schemaVersion\": 1");
    let errors = plan_errors(&schema_1);
    for fragment in [
        "selectedTarget.windowsSubsystem requires build-plan schema 2",
        "declares unsafePolicy, which requires build-plan schema 2",
        "declares nativeLibraries, which requires build-plan schema 2",
    ] {
        assert!(
            errors.iter().any(|error| error.contains(fragment)),
            "{fragment}: {errors:#?}"
        );
    }

    let errors = plan_errors(
        &text
            .replace(",\n    \"windowsSubsystem\": \"console\"", "")
            .replace(",\n      \"unsafePolicy\": \"allow\"", ""),
    );
    for fragment in [
        "a binary selected target requires a windowsSubsystem",
        "requires an unsafePolicy in build-plan schema 2",
    ] {
        assert!(
            errors.iter().any(|error| error.contains(fragment)),
            "{fragment}: {errors:#?}"
        );
    }

    for (libraries, fragment) in [
        (
            math_libraries().replace("searchPath", "linkerArgument"),
            "unknown variant `linkerArgument`",
        ),
        (
            math_libraries().replace("\"path\": \"native/lib\"", "\"path\": \"../outside\""),
            "without parent traversal",
        ),
        (
            math_libraries().replace(
                &format!("\"name\": \"{MATH_LIBRARY}\""),
                "\"name\": \"-Wl,-undefined\"",
            ),
            "not a library name",
        ),
        (
            math_libraries().replace("\"dynamic\"", "\"shared\""),
            "unknown variant `shared`",
        ),
    ] {
        let errors = plan_errors(&schema_2_plan(&libraries, "allow"));
        assert!(
            errors.iter().any(|error| error.contains(fragment)),
            "{fragment}: {errors:#?}"
        );
    }
}

#[test]
fn a_build_plan_links_its_package_libraries_and_refuses_an_unenforced_deny_policy() {
    let directory = ExecutionDirectory::new();
    std::fs::create_dir_all(directory.path().join("src")).unwrap();
    std::fs::create_dir_all(directory.path().join("native/lib")).unwrap();
    std::fs::write(directory.path().join("src/main.doria"), CBRT).unwrap();
    let plan_path = directory.path().join("plan.json");
    std::fs::write(&plan_path, schema_2_plan(&math_libraries(), "allow")).unwrap();

    let (_, graph) = doriac::load_build_plan_file(&plan_path).unwrap();
    let mir = doriac::lower_compilation_graph_to_mir(&graph).unwrap();
    let plan = doriac::compilation_graph::native_linking(&graph)
        .resolve(&mir, CTarget::host())
        .unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    assert_eq!(
        plan.items[0],
        doriac::native_link::LinkItem::SearchPath(root.join("native/lib"))
    );
    let BackendOutput::Executable { bytes, .. } =
        doriac::compile_compilation_graph(&graph).unwrap()
    else {
        panic!("a native plan builds an executable");
    };
    let out = directory.path().join(executable_name());
    doriac::backend::publish_output(
        &out,
        BackendOutput::Executable {
            extension: String::new(),
            bytes,
            runtime_files: Vec::new(),
        },
    )
    .unwrap();
    let output = run(&out);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true");

    // Libraries belong to the package that declares them.
    std::fs::write(&plan_path, schema_2_plan("[]", "allow")).unwrap();
    let (_, graph) = doriac::load_build_plan_file(&plan_path).unwrap();
    let diagnostics = doriac::compile_compilation_graph(&graph).unwrap_err();
    assert_eq!(diagnostics[0].code, "E0804", "{diagnostics:#?}");
    assert!(diagnostics[0]
        .message
        .contains("`math` in package `acme/linking`"));

    // Decision 0148 section 25: the package policy denies every unsafe
    // form of its sources, the extern block first.
    std::fs::write(&plan_path, schema_2_plan(&math_libraries(), "deny")).unwrap();
    let (_, graph) = doriac::load_build_plan_file(&plan_path).unwrap();
    let diagnostics = doriac::compile_compilation_graph(&graph).unwrap_err();
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code == "E0815"),
        "{diagnostics:#?}"
    );
    assert_eq!(
        diagnostics[0].title.as_str(),
        "Unsafe Code Denied By This Package"
    );
    assert!(diagnostics[0]
        .message
        .contains("package `acme/linking` sets `unsafe = \"deny\"`"));
}

/// Decision 0148 acceptance 1, 2, 4, 5, 6 and 11: the package in
/// `examples/ffi/zlib` binds zlib, compresses through region pointers with
/// no copy, streams through a foreign `z_stream` whose `uLong` fields follow
/// the target, counts zlib's allocations in C-callable Doria functions that
/// reach a shared counter through `opaque`, and reads a buffer `malloc`
/// owns through an owner class's region.
const ZLIB_PACKAGE: &str = include_str!("../../../examples/ffi/zlib/src/main.doria");

/// The package's output, which the durable parity manifest also checks.
const ZLIB_OUTPUT: &str = include_str!("fixtures/native_io/zlib/expected_stdout");

/// One way this host links zlib: its name, the direct flags and the
/// schema-2 `inputs` and `runtimeFiles` Baton would write for them.
struct ZlibLink {
    name: &'static str,
    flags: Vec<(&'static str, String)>,
    plan: String,
}

/// The ways CI provisions zlib (Decision 0148 acceptance 3): the default
/// search on Linux and macOS, and on Windows vcpkg's import library with its
/// DLL and its static library. CI installs zlib 1.4 from
/// examples/ffi/zlib/vcpkg.json with each triplet in its own install root
/// under `DORIA_ZLIB_ROOT`.
fn zlib_links() -> Vec<ZlibLink> {
    if !cfg!(windows) {
        return vec![ZlibLink {
            name: "dynamic",
            flags: vec![("--link-library", "zlib=z".to_string())],
            plan: r#"[{ "name": "zlib", "link": "dynamic", "inputs": [{ "kind": "library", "name": "z" }] }]"#
                .to_string(),
        }];
    }
    let root = std::env::var_os("DORIA_ZLIB_ROOT").unwrap_or_else(|| {
        panic!(
            "set DORIA_ZLIB_ROOT to a directory holding one vcpkg install root \
             per triplet, made by running `vcpkg install --triplet <triplet> \
             --x-manifest-root=examples/ffi/zlib \
             --x-install-root=<DORIA_ZLIB_ROOT>/<triplet>` for x64-windows and \
             x64-windows-static-md"
        )
    });
    let path = |triplet: &str, child: &str| {
        Path::new(&root)
            .join(triplet)
            .join(triplet)
            .join(child)
            .display()
            .to_string()
            .replace('\\', "/")
    };
    let dynamic_lib = path("x64-windows", "lib");
    let dll = path("x64-windows", "bin/libz.dll");
    let static_lib = path("x64-windows-static-md", "lib");
    vec![
        ZlibLink {
            name: "dynamic",
            flags: vec![
                ("--link-library", "zlib=libz".to_string()),
                ("--link-search", format!("zlib={dynamic_lib}")),
                ("--runtime-file", format!("zlib={dll}")),
            ],
            plan: format!(
                r#"[{{ "name": "zlib", "link": "dynamic", "inputs": [{{ "kind": "searchPath", "path": "{dynamic_lib}" }}, {{ "kind": "library", "name": "libz" }}], "runtimeFiles": ["{dll}"] }}]"#
            ),
        },
        ZlibLink {
            name: "static",
            flags: vec![
                ("--link-library", "zlib=static:libzs".to_string()),
                ("--link-search", format!("zlib={static_lib}")),
            ],
            plan: format!(
                r#"[{{ "name": "zlib", "link": "static", "inputs": [{{ "kind": "searchPath", "path": "{static_lib}" }}, {{ "kind": "library", "name": "libzs" }}] }}]"#
            ),
        },
    ]
}

/// Publishes an executable with its runtime files into `directory/bin` and
/// runs it.
fn publish_and_run(
    directory: &ExecutionDirectory,
    bytes: Vec<u8>,
    runtime_files: Vec<std::path::PathBuf>,
) -> std::process::Output {
    let out = directory.path().join("bin").join(executable_name());
    doriac::backend::publish_output(
        &out,
        BackendOutput::Executable {
            extension: String::new(),
            bytes,
            runtime_files,
        },
    )
    .unwrap();
    run(&out)
}

#[test]
fn the_zlib_package_links_from_direct_flags_on_both_profiles() {
    let mir = program(ZLIB_PACKAGE);
    for link in zlib_links() {
        for profile in NativeProfile::AVAILABLE {
            let executable = doriac::codegen_native::generate_linked_executable(
                &mir,
                *profile,
                &linking(&link.flags),
            )
            .unwrap_or_else(|error| panic!("{} {profile:?}: {error:?}", link.name));
            let directory = ExecutionDirectory::new();
            let output = publish_and_run(&directory, executable.bytes, executable.runtime_files);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{} {profile:?}: {output:?}",
                link.name
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                ZLIB_OUTPUT,
                "{} {profile:?}",
                link.name
            );
            assert!(
                output.stderr.is_empty(),
                "{} {profile:?}: {output:?}",
                link.name
            );
        }
    }
}

#[test]
fn the_zlib_package_links_from_a_schema_2_plan_on_both_profiles() {
    for link in zlib_links() {
        for profile in NativeProfile::AVAILABLE {
            let directory = ExecutionDirectory::new();
            std::fs::create_dir_all(directory.path().join("src")).unwrap();
            std::fs::write(directory.path().join("src/main.doria"), ZLIB_PACKAGE).unwrap();
            let plan_path = directory.path().join("plan.json");
            std::fs::write(
                &plan_path,
                schema_2_plan_for_profile(&link.plan, "allow", *profile),
            )
            .unwrap();
            let (_, graph) = doriac::load_build_plan_file(&plan_path)
                .unwrap_or_else(|error| panic!("{} {profile:?}: {error:#?}", link.name));
            let BackendOutput::Executable {
                bytes,
                runtime_files,
                ..
            } = doriac::compile_compilation_graph(&graph)
                .unwrap_or_else(|error| panic!("{} {profile:?}: {error:#?}", link.name))
            else {
                panic!("a native plan builds an executable");
            };
            let output = publish_and_run(&directory, bytes, runtime_files);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{} {profile:?}: {output:?}",
                link.name
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                ZLIB_OUTPUT,
                "{} {profile:?}",
                link.name
            );
        }
    }
}

/// Decision 0148 section 23: the zlib package's regions take their
/// surroundings as inputs with the marshalling kind of each value, and
/// return the ones zlib or the region writes, including the `Bytes` a
/// writable region views and the lengths whose addresses zlib receives.
#[test]
fn zlib_regions_name_their_inputs_and_write_backs() {
    use doriac::mir::UnsafeRegionValueKind;
    let mir = program(ZLIB_PACKAGE);
    let main = mir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("`main` is emitted");
    let named = |values: &[doriac::mir::UnsafeRegionValue]| {
        values
            .iter()
            .map(|value| {
                let local = &main.locals[value.local.0];
                (
                    local.name.trim_start_matches('$').to_string(),
                    value.kind,
                    value.nullable,
                )
            })
            .collect::<Vec<_>>()
    };
    let region = |name: &str| {
        main.unsafe_regions
            .iter()
            .find(|region| {
                region
                    .inputs
                    .iter()
                    .any(|value| main.locals[value.local.0].name.trim_start_matches('$') == name)
            })
            .unwrap_or_else(|| panic!("a region of `main` uses `{name}`"))
    };
    for region in &main.unsafe_regions {
        assert!(region
            .outputs
            .iter()
            .all(|output| region.inputs.contains(output)));
    }
    let compress = region("packedLength");
    let inputs = named(&compress.inputs);
    let outputs = named(&compress.outputs);
    for expected in [
        ("packed".to_string(), UnsafeRegionValueKind::Buffer, false),
        (
            "packedLength".to_string(),
            UnsafeRegionValueKind::Native,
            false,
        ),
        ("input".to_string(), UnsafeRegionValueKind::Buffer, false),
    ] {
        assert!(inputs.contains(&expected), "{expected:?} in {inputs:?}");
    }
    assert!(
        outputs.contains(&("packed".to_string(), UnsafeRegionValueKind::Buffer, false)),
        "{outputs:?}"
    );
    assert!(
        outputs.contains(&(
            "packedLength".to_string(),
            UnsafeRegionValueKind::Native,
            false
        )),
        "{outputs:?}"
    );
    assert!(
        !outputs.iter().any(|(name, ..)| name == "input"),
        "{outputs:?}"
    );

    let deflate = region("stream");
    let inputs = named(&deflate.inputs);
    assert!(
        inputs.contains(&("stream".to_string(), UnsafeRegionValueKind::Native, false)),
        "{inputs:?}"
    );
    assert!(
        inputs.contains(&(
            "version".to_string(),
            UnsafeRegionValueKind::ForeignString,
            false
        )),
        "{inputs:?}"
    );
    assert!(named(&deflate.outputs).contains(&(
        "stream".to_string(),
        UnsafeRegionValueKind::Native,
        false
    )));
}
