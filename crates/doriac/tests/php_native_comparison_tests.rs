//! PHP output and native output, compared over every program on disk
//! (Decision 0148, amendment of 2026-12-18).
//!
//! Each program the compiler accepts compiles to PHP and to a native
//! executable. Both run and must print the same output, write the same
//! errors and exit with the same status, unless the difference is listed in
//! `DIFFERENCES` with its reason. A program PHP output rejects must be
//! rejected with one of the diagnostics `PHP_REJECTIONS` lists; a program
//! native output cannot build is skipped and counted.
//!
//! `DORIA_PHP_NATIVE_ONLY=<text>` compares only the programs whose path
//! contains the text, `DORIA_PHP_NATIVE_REPORT=1` lists every program by
//! outcome, and `DORIA_PHP_NATIVE_DUMP=<directory>` keeps each program's PHP
//! output in that directory.

#[path = "common/execution_directory.rs"]
mod execution_directory;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use doriac::backend::{self, BackendOutput, BackendTarget};
use execution_directory::ExecutionDirectory;

/// Diagnostics PHP output reports for programs PHP cannot run: the PHP-only
/// rejections and E0784, the unsafe code the native companion library does
/// not run for PHP output yet.
const PHP_REJECTIONS: &[&str] = &["B1301", "B2001", "B2301", "B2501", "B4601", "E0784"];

/// Programs whose PHP and native runs differ, and why.
const DIFFERENCES: &[(&str, &str)] = &[];

#[derive(Debug, PartialEq, Eq)]
struct Run {
    status: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

enum Outcome {
    /// The compiler rejects the program, or native output cannot build it;
    /// the text says which.
    Skipped(String),
    /// PHP output rejects the program with a PHP-only diagnostic.
    RejectedByPhp(String),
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

/// Runs `command` in `directory` with no input, for at most 20 seconds.
/// The compiler's launch policy retries a native program another worker's
/// fork still holds open for writing.
fn run(mut command: Command, directory: &ExecutionDirectory) -> Run {
    command
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = doriac::native_process::spawn(&mut command).expect("the program starts");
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
        if let Some(status) = child.try_wait().expect("process status") {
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
    Run {
        status,
        stdout: normalize(out.join().expect("stdout reader")),
        stderr: normalize(err.join().expect("stderr reader")),
    }
}

fn run_php(output: BackendOutput, dump: &str) -> Result<Run, String> {
    let directory = ExecutionDirectory::new();
    let path = directory.path().join("main.php");
    backend::publish_output(&path, output).map_err(|error| error.message)?;
    if let Some(target) = std::env::var_os("DORIA_PHP_NATIVE_DUMP") {
        let target = PathBuf::from(target).join(dump);
        std::fs::create_dir_all(&target).map_err(|error| error.to_string())?;
        std::fs::copy(&path, target.join("main.php")).map_err(|error| error.to_string())?;
    }
    let mut command = Command::new("php");
    command.arg(&path);
    Ok(run(command, &directory))
}

fn run_native(output: BackendOutput) -> Result<Run, String> {
    let directory = ExecutionDirectory::new();
    let path = directory.path().join(if cfg!(windows) {
        "program.exe"
    } else {
        "program"
    });
    backend::publish_output(&path, output).map_err(|error| error.message)?;
    Ok(run(Command::new(&path), &directory))
}

fn compare(path: &Path) -> Outcome {
    let display = path
        .strip_prefix(repository())
        .unwrap_or(path)
        .display()
        .to_string();
    let text = std::fs::read_to_string(path).expect("program text");
    let Ok(hir) = doriac::lower_source(&display, &text) else {
        return Outcome::Skipped("rejected by the compiler".into());
    };
    let native = match backend::emit(&hir, BackendTarget::Native) {
        Ok(native) => native,
        Err(error) => return Outcome::Skipped(format!("native output: {}", error.message)),
    };
    let php = match backend::emit(&hir, BackendTarget::Php) {
        Ok(output) => output,
        Err(error) => {
            let codes = error
                .diagnostics
                .iter()
                .flatten()
                .map(|diagnostic| diagnostic.code.to_string())
                .collect::<Vec<_>>();
            return if !codes.is_empty()
                && codes.iter().all(|code| PHP_REJECTIONS.contains(&&**code))
            {
                Outcome::RejectedByPhp(codes.join(", "))
            } else {
                Outcome::Failed(error.message)
            };
        }
    };
    let expected = match run_native(native) {
        Ok(run) => run,
        Err(message) => return Outcome::Failed(format!("native output: {message}")),
    };
    let actual = match run_php(php, &display.replace(['/', '.'], "_")) {
        Ok(run) => run,
        Err(message) => return Outcome::Failed(message),
    };
    if expected == actual {
        Outcome::Same
    } else {
        Outcome::Different(format!(
            "status {:?} / {:?}\n--- native stdout\n{}\n--- PHP stdout\n{}\n--- native stderr\n{}\n--- PHP stderr\n{}",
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
fn php_output_runs_every_program_as_native_output_does() {
    let only = std::env::var("DORIA_PHP_NATIVE_ONLY").ok();
    let mut same = Vec::new();
    let mut skipped = Vec::new();
    let mut rejected = Vec::new();
    let mut documented = Vec::new();
    let mut failures = Vec::new();
    let programs = programs()
        .into_iter()
        .map(|path| {
            let display = path
                .strip_prefix(repository())
                .unwrap_or(&path)
                .display()
                .to_string();
            (path, display)
        })
        .filter(|(_, display)| {
            only.as_ref()
                .is_none_or(|only| display.contains(only.as_str()))
        })
        .collect::<Vec<_>>();
    // Building native output dominates the time; a few programs compile at
    // once.
    let next = AtomicUsize::new(0);
    let outcomes = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .clamp(1, 3);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some((path, display)) = programs.get(index) else {
                    break;
                };
                let outcome = compare(path);
                outcomes
                    .lock()
                    .expect("outcomes")
                    .push((display.clone(), outcome));
            });
        }
    });
    let mut outcomes = outcomes.into_inner().expect("outcomes");
    outcomes.sort_by(|left, right| left.0.cmp(&right.0));
    for (display, outcome) in outcomes {
        match outcome {
            Outcome::Skipped(reason) => skipped.push(format!("{display}: {reason}")),
            Outcome::RejectedByPhp(codes) => rejected.push(format!("{display}: {codes}")),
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
        "same behavior: {}\ndocumented differences: {}\nrejected by PHP output: {}\nskipped (rejected by the compiler or native output): {}\nfailing: {}\n",
        same.len(),
        documented.len(),
        rejected.len(),
        skipped.len(),
        failures.len(),
    );
    for difference in &documented {
        report.push_str(&format!("  documented: {difference}\n"));
    }
    eprintln!("{report}");
    if std::env::var_os("DORIA_PHP_NATIVE_REPORT").is_some() {
        for program in &same {
            eprintln!("same: {program}");
        }
        for program in &rejected {
            eprintln!("rejected by PHP output: {program}");
        }
        for program in &skipped {
            eprintln!("skipped: {program}");
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
