//! PHP output from MIR, compared with syntax-tree PHP output over every
//! program on disk (Decision 0148, amendment of 2026-12-18).
//!
//! Each program compiles both ways. Where both produce PHP, both run and
//! must print the same output and exit with the same status, unless the
//! difference is listed in `DIFFERENCES` with its reason. A program that
//! uses a construct PHP output from MIR does not write yet names that
//! construct; every such construct must be one `NOT_YET_COVERED` lists.
//!
//! `DORIA_PHP_MIR_ONLY=<text>` compares only the programs whose path
//! contains the text, `DORIA_PHP_MIR_REPORT=1` lists every program by
//! outcome, and `DORIA_PHP_MIR_DUMP=<directory>` keeps each program's PHP
//! output from MIR in that directory.

#[path = "common/execution_directory.rs"]
mod execution_directory;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use doriac::backend::{self, BackendOutput, BackendTarget};
use doriac::codegen_php::PhpFromMirError;
use execution_directory::ExecutionDirectory;

/// Constructs the MIR emitter's next slice writes (collections, strings,
/// I/O, streams, closures, ownership cleanup and the rest of the language
/// surface PHP output carries today).
const NOT_YET_COVERED: &[&str] = &[
    "C boundary conversions",
    "C-callable functions",
    "UInt64 to float conversion",
    "byte regions",
    "cancellation",
    "class values of this kind",
    "collections",
    "comparisons of this kind",
    "constructor calls on other objects",
    "deadlines",
    "dispatchers that read the Error from several locals",
    "displaying values of this kind",
    "error switches with a catch-all and a fallback",
    "foreign code",
    "grouped assignment",
    "I/O operations",
    "inline value classes",
    "inline values",
    "interface values of values",
    "loop edges that skip the latch",
    "mixed values",
    "nullable values of this kind",
    "payload enums",
    "program arguments",
    "property takes of interface values",
    "property values a construction supplies",
    "runtime-owned classes",
    "shared references",
    "specializations of compiler-known classes",
    "specializations of compiler-known functions",
    "string operations",
    "switches over values",
    "system codes",
    "terminal operations",
    "type arguments other than values, strings, classes and interfaces",
    "type tests of this kind",
    "unsafe regions",
    "writable arguments that are not places",
];

/// Programs whose two PHP outputs behave differently, and why.
const DIFFERENCES: &[(&str, &str)] = &[
    (
        "crates/doriac/tests/fixtures/native_stack/dictionary_get.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "crates/doriac/tests/fixtures/native_stack/dictionary_index.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "crates/doriac/tests/fixtures/native_stack/dictionary_set_remove.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "crates/doriac/tests/fixtures/native_stack/int_parse.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "crates/doriac/tests/fixtures/native_stack/list_first.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "crates/doriac/tests/fixtures/native_stack/list_index.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "crates/doriac/tests/fixtures/native_stack/list_pop.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "examples/native/main_stage23_int_parse.doria",
        INT_PARSE_UNDECLARED,
    ),
    (
        "examples/native/main_stage23_mixed_collections.doria",
        "syntax-tree PHP output displays the mixed box in place of its value; PHP output from MIR matches native output",
    ),
    (
        "examples/native/main_stage23_mixed_round_trip.doria",
        "syntax-tree PHP output calls a method on the mixed box in place of its payload; PHP output from MIR matches native output",
    ),
    (
        "examples/native/main_stage23_mixed_shared_take_panic.doria",
        "syntax-tree PHP output takes a payload another copy of the mixed value shares; PHP output from MIR panics with P1321, as native output does",
    ),
    (
        "examples/native/main_stage23c_oversized_fill_panic.doria",
        "syntax-tree PHP output exhausts memory filling the list; PHP output from MIR panics with P1313 before allocating, as native output does",
    ),
];

const INT_PARSE_UNDECLARED: &str = "syntax-tree PHP output calls `Int::parse` on a PHP class it never declares; PHP output from MIR parses the text and matches native output";

#[derive(Debug, PartialEq, Eq)]
struct Run {
    status: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

enum Outcome {
    /// Syntax-tree PHP output rejects the program.
    Rejected,
    /// Syntax-tree PHP output stops on a compiler invariant.
    SyntaxTreePanicked(String),
    NotYetCovered(&'static str),
    /// PHP output from MIR failed where syntax-tree output succeeded.
    Failed(String),
    Same,
    Different(String),
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn programs() -> Vec<PathBuf> {
    fn collect(directory: &Path, programs: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, programs);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "doria")
            {
                programs.push(path);
            }
        }
    }
    let root = repository();
    let mut programs = Vec::new();
    collect(&root.join("examples"), &mut programs);
    collect(&root.join("crates/doriac/tests/fixtures"), &mut programs);
    programs.sort();
    programs
}

fn run_php(output: BackendOutput, dump: Option<&str>) -> Result<Run, String> {
    let directory = ExecutionDirectory::new();
    let path = directory.path().join("main.php");
    backend::publish_output(&path, output).map_err(|error| error.message)?;
    if let (Some(dump), Some(target)) = (dump, std::env::var_os("DORIA_PHP_MIR_DUMP")) {
        let target = PathBuf::from(target).join(dump);
        std::fs::create_dir_all(&target).map_err(|error| error.to_string())?;
        std::fs::copy(&path, target.join("main.php")).map_err(|error| error.to_string())?;
    }
    let mut child = Command::new("php")
        .arg(&path)
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("PHP 8.4 runs the differential comparison");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().expect("PHP process status") {
            break status.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let directory_text = directory.path().display().to_string();
    let normalize = |bytes: Vec<u8>| {
        String::from_utf8_lossy(&bytes)
            .replace(&directory_text, "<directory>")
            .into_bytes()
    };
    Ok(Run {
        status,
        stdout: normalize(out.join().expect("stdout reader")),
        stderr: normalize(err.join().expect("stderr reader")),
    })
}

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-text panic".into())
}

fn compare(path: &Path) -> Outcome {
    let display = path
        .strip_prefix(repository())
        .unwrap_or(path)
        .display()
        .to_string();
    let text = std::fs::read_to_string(path).expect("program text");
    let Ok(hir) = doriac::lower_source(&display, &text) else {
        return Outcome::Rejected;
    };
    let syntax_tree = match std::panic::catch_unwind(|| backend::emit(&hir, BackendTarget::Php)) {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return Outcome::Rejected,
        Err(panic) => return Outcome::SyntaxTreePanicked(panic_message(panic)),
    };
    let from_mir = match std::panic::catch_unwind(|| backend::emit_php_from_mir(&hir)) {
        Ok(Ok(output)) => output,
        Ok(Err(PhpFromMirError::NotYetCovered(construct))) => {
            return Outcome::NotYetCovered(construct);
        }
        Ok(Err(PhpFromMirError::Backend(error))) => return Outcome::Failed(error.message),
        Err(panic) => return Outcome::Failed(format!("panicked: {}", panic_message(panic))),
    };
    let expected = match run_php(syntax_tree, None) {
        Ok(run) => run,
        Err(message) => return Outcome::Failed(format!("syntax-tree output: {message}")),
    };
    let dump = display.replace(['/', '.'], "_");
    let actual = match run_php(from_mir, Some(&dump)) {
        Ok(run) => run,
        Err(message) => return Outcome::Failed(message),
    };
    if expected == actual {
        Outcome::Same
    } else {
        Outcome::Different(format!(
            "status {:?} / {:?}\n--- syntax-tree stdout\n{}\n--- MIR stdout\n{}\n--- syntax-tree stderr\n{}\n--- MIR stderr\n{}",
            expected.status,
            actual.status,
            String::from_utf8_lossy(&expected.stdout),
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected.stderr),
            String::from_utf8_lossy(&actual.stderr),
        ))
    }
}

#[test]
fn php_output_from_mir_matches_syntax_tree_output_for_every_program() {
    let only = std::env::var("DORIA_PHP_MIR_ONLY").ok();
    let mut same = Vec::new();
    let mut rejected = 0;
    let mut syntax_tree_panics = Vec::new();
    let mut not_yet: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut documented = Vec::new();
    let mut failures = Vec::new();
    for path in programs() {
        let display = path
            .strip_prefix(repository())
            .unwrap_or(&path)
            .display()
            .to_string();
        if only
            .as_ref()
            .is_some_and(|only| !display.contains(only.as_str()))
        {
            continue;
        }
        match compare(&path) {
            Outcome::Rejected => rejected += 1,
            Outcome::SyntaxTreePanicked(message) => {
                syntax_tree_panics.push(format!("{display}: {message}"));
            }
            Outcome::NotYetCovered(construct) => {
                not_yet.entry(construct).or_default().push(display);
            }
            Outcome::Same => same.push(display),
            Outcome::Different(detail) => {
                match DIFFERENCES.iter().find(|(program, _)| *program == display) {
                    Some((_, reason)) => documented.push(format!("{display}: {reason}")),
                    None => failures.push(format!("{display} behaves differently\n{detail}")),
                }
            }
            Outcome::Failed(message) => failures.push(format!("{display} failed: {message}")),
        }
    }
    let mut report = format!(
        "same behavior: {}\ndocumented differences: {}\nrejected by syntax-tree PHP output: {rejected}\nsyntax-tree PHP output panics: {}\nnot yet covered: {}\nfailing: {}\n",
        same.len(),
        documented.len(),
        syntax_tree_panics.len(),
        not_yet.values().map(Vec::len).sum::<usize>(),
        failures.len(),
    );
    for (construct, programs) in &not_yet {
        report.push_str(&format!("  {construct}: {}\n", programs.len()));
    }
    for panic in &syntax_tree_panics {
        report.push_str(&format!("  syntax-tree panic: {panic}\n"));
    }
    for difference in &documented {
        report.push_str(&format!("  documented: {difference}\n"));
    }
    eprintln!("{report}");
    if std::env::var_os("DORIA_PHP_MIR_REPORT").is_some() {
        for program in &same {
            eprintln!("same: {program}");
        }
        for (construct, programs) in &not_yet {
            for program in programs {
                eprintln!("not yet covered ({construct}): {program}");
            }
        }
    }
    let unlisted = not_yet
        .keys()
        .filter(|construct| !NOT_YET_COVERED.contains(construct))
        .collect::<Vec<_>>();
    assert!(
        unlisted.is_empty(),
        "constructs missing from NOT_YET_COVERED: {unlisted:?}"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
