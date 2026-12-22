//! Regression coverage for deterministic compiler-bundled runtime artifacts.
//!
//! The old build selected dependency rlibs by modification time. Host and
//! target copies shared a directory, so one revision could bundle materially
//! different runtimes depending on Cargo scheduling. These tests exercise the
//! replacement contract at its observable boundary: Cargo builds `doria-rt`
//! from its own manifest, and every clean build agrees with the archive bundled
//! into this compiler.

use std::path::{Path, PathBuf};
use std::process::Command;

use doriac::runtime_artifact::{RuntimeArtifact, RuntimeOrigin};

include!("../src/runtime_archive.rs");

struct ScratchDirectory {
    path: PathBuf,
}

impl ScratchDirectory {
    fn new(path: PathBuf) -> Self {
        if path.exists() {
            std::fs::remove_dir_all(&path).expect("remove stale runtime reproducibility scratch");
        }
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("doriac lives under the workspace crates directory")
        .to_path_buf()
}

fn target_triple() -> &'static str {
    env!("DORIA_RT_EXPECTED_TARGET")
}

fn archive_filename() -> &'static str {
    if target_triple().ends_with("windows-msvc") {
        "doria_rt.lib"
    } else {
        "libdoria_rt.a"
    }
}

fn build_runtime_into(target_dir: &Path, profile: &str) -> PathBuf {
    let root = workspace_root();
    let mut command = Command::new(env!("CARGO"));
    command
        .arg("build")
        .arg("--manifest-path")
        .arg(root.join("crates/doria-rt/Cargo.toml"))
        .arg("--package")
        .arg("doria-rt")
        .arg("--locked")
        .arg("--target")
        .arg(target_triple())
        .env("CARGO_TARGET_DIR", target_dir)
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("CARGO_INCREMENTAL", "0");
    if profile == "release" {
        command.arg("--release");
    }
    if std::env::var("CARGO_NET_OFFLINE").is_ok_and(|value| value == "true") {
        command.arg("--offline");
    }
    let output = command
        .output()
        .expect("failed to invoke Cargo for doria-rt");
    assert!(
        output.status.success(),
        "building doria-rt failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let archive = target_dir
        .join(target_triple())
        .join(profile)
        .join(archive_filename());
    assert!(
        archive.is_file(),
        "Cargo did not produce the runtime archive at {}",
        archive.display()
    );
    archive
}

fn identity(archive: &Path) -> (Option<u64>, Option<String>) {
    let provenance = RuntimeArtifact {
        path: archive.to_path_buf(),
        origin: RuntimeOrigin::CompilerBundled,
        metadata: None,
    }
    .provenance();
    (provenance.bytes, provenance.sha256)
}

fn bundled_runtime(profile: &str) -> PathBuf {
    let path = match profile {
        "debug" => option_env!("DORIA_RT_BUILT_DEBUG_PATH"),
        "release" => option_env!("DORIA_RT_BUILT_RELEASE_PATH"),
        other => panic!("unknown runtime profile {other}"),
    };
    path.map(PathBuf::from)
        .unwrap_or_else(|| panic!("a bundled-runtime build must record its {profile} archive"))
}

#[test]
fn php_publication_probe_without_ffi_extension_reports_unavailable() {
    if !cfg!(feature = "bundled-runtime") {
        return;
    }
    let Ok(php) = Command::new("php")
        .args([
            "-n",
            "-r",
            "echo extension_loaded('FFI') ? 'available' : 'absent';",
        ])
        .output()
    else {
        eprintln!("no-extension PHP publication regression unavailable: PHP was not found");
        return;
    };
    assert!(php.status.success(), "{php:?}");
    assert!(php.stderr.is_empty(), "{php:?}");
    if php.stdout == b"available" {
        eprintln!(
            "no-extension PHP publication regression unavailable: PHP -n retains built-in FFI"
        );
        return;
    }
    assert_eq!(php.stdout, b"absent");
    let scratch = ScratchDirectory::new(
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("php-publication-without-ffi"),
    );
    std::fs::create_dir_all(scratch.path()).unwrap();
    let output = Command::new("php")
        .arg("-r")
        .arg(concat!(
            "require $argv[1]; $environment = current_environment(); ",
            "unset($environment['DORIA_RT_PATH']); ",
            "$environment['CARGO_TARGET_DIR'] = $argv[3] . '/empty-target'; ",
            "mkdir($environment['CARGO_TARGET_DIR']); ",
            "verify_installed_php_compiler($argv[2], $environment, $argv[3], ['-n']);",
        ))
        .arg(workspace_root().join("scripts/refresh_development_toolchain.php"))
        .arg(env!("CARGO_BIN_EXE_doriac"))
        .arg(scratch.path())
        .current_dir(workspace_root())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("FFI extension absent"), "{stdout}");
    assert!(stdout.contains("positive execution skipped"), "{stdout}");
    assert!(!stdout.contains("execution validated"), "{stdout}");
    assert_eq!(
        std::fs::read_dir(scratch.path().join("empty-target"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn one_revision_produces_one_runtime_archive() {
    if !cfg!(feature = "bundled-runtime") {
        return;
    }

    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"));
    for profile in ["debug", "release"] {
        let bundled = bundled_runtime(profile);
        let first_scratch =
            ScratchDirectory::new(scratch.join(format!("runtime-reproducibility-{profile}-first")));
        let second_scratch = ScratchDirectory::new(
            scratch.join(format!("runtime-reproducibility-{profile}-second")),
        );
        let clean = |scratch: &ScratchDirectory| {
            // The bundled runtime runs where this test does.
            let prelinked = prelinks_runtime(target_triple(), target_triple());
            let profile = if prelinked { "release" } else { profile };
            let archive = build_runtime_into(scratch.path(), profile);
            if !target_triple().contains("windows") {
                privatize_c_functions(&archive, target_triple());
            }
            if prelinked {
                prelink_runtime(&archive);
            }
            archive
        };
        let first = clean(&first_scratch);
        let second = clean(&second_scratch);

        let bundled_identity = identity(&bundled);
        let first_identity = identity(&first);
        let second_identity = identity(&second);
        assert!(
            bundled_identity.1.is_some(),
            "bundled {profile} runtime was unreadable"
        );
        assert_eq!(
            bundled_identity, first_identity,
            "the compiler-bundled {profile} runtime differs from a clean build"
        );
        assert_eq!(
            first_identity, second_identity,
            "one revision produced different {profile} runtime archives in clean directories"
        );
    }
}

#[test]
fn bundled_runtime_sidecar_describes_the_archive() {
    if !cfg!(feature = "bundled-runtime") {
        return;
    }

    for profile in ["debug", "release"] {
        let bundled = bundled_runtime(profile);
        let mut metadata_name = bundled
            .file_name()
            .expect("runtime archive filename")
            .to_os_string();
        metadata_name.push(".doria-runtime.json");
        let metadata_path = bundled.with_file_name(metadata_name);
        let document = std::fs::read_to_string(&metadata_path)
            .unwrap_or_else(|error| panic!("reading {}: {error}", metadata_path.display()));
        let (bytes, sha256) = identity(&bundled);
        let bytes = bytes.expect("runtime archive size");
        let sha256 = sha256.expect("runtime archive digest");

        assert!(document.contains(&format!("\"profile\": \"{profile}\"")));
        assert!(document.contains(&format!("\"bytes\": {bytes}")));
        assert!(document.contains(&format!("\"sha256\": \"{sha256}\"")));
    }
}

#[test]
fn runtime_archives_of_programs_with_foreign_code_define_no_c_function() {
    if !cfg!(feature = "bundled-runtime") {
        return;
    }
    let archives = if target_triple().contains("windows") {
        [
            option_env!("DORIA_RT_BUILT_DEBUG_CRT_PATH"),
            option_env!("DORIA_RT_BUILT_RELEASE_CRT_PATH"),
        ]
    } else {
        [
            option_env!("DORIA_RT_BUILT_DEBUG_PATH"),
            option_env!("DORIA_RT_BUILT_RELEASE_PATH"),
        ]
    };
    for path in archives {
        let path = path.expect("a bundled-runtime build must record its archives");
        let archive = std::fs::read(path).unwrap();
        let write = format!("{}dr_v1_exit_process", c_symbol_mark(target_triple()));
        assert!(archive_symbols(&archive).contains(&write.as_str()));
        assert_eq!(
            c_function_names(&archive, target_triple()),
            [""; 0],
            "{path}"
        );
    }
}
