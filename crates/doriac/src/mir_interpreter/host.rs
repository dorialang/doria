//! Programs with unsafe code run under the interpreter in a host process of
//! their own (Decision 0148, amendment of 2026-12-19, "Own host process").
//!
//! The native companion library shares the interpreter's address space, so
//! what its C code writes goes to the standard streams of whichever process
//! runs the interpreter. A program with a companion therefore runs in a child
//! compiler process started through the hidden host command, whose standard
//! input, output and error are the program's own: pipes from the process that
//! asked for the run. The host writes the program's Doria output to them as
//! native code does, at each write, so C output lands in native order. The
//! outcome the streams cannot carry (the exit status the program reported,
//! its runtime diagnostic, the interpreter's files and trace) comes back
//! through a report file. A program without a companion runs in the calling
//! process, with captured streams.
//!
//! The child receives the validated MIR itself, serialized. Lowering the
//! sources again in the child would run what the sources lower to there,
//! which is not always what the caller validated: a caller may hold MIR it
//! built or changed, and a host built from other sources lowers differently.
//! A serialized program is the caller's program by construction.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use super::{
    InterpreterError, InterpreterIoOutput, InterpreterLimits, InterpreterOutput, MirIo, MirIoTrace,
    MirIoWriteFailure,
};
use crate::diagnostics::Diagnostic;
use crate::mir;
use crate::source::Span;

/// The hidden command through which an executable serves as the host, with
/// [`serve_host`].
pub const HOST_COMMAND: &str = "interpreter-host";

/// The version of the request and report this module exchanges with a host.
const PROTOCOL_VERSION: u32 = 1;

/// The status a host exits with when it could not run the program at all;
/// its report says why.
const HOST_FAILURE_STATUS: i32 = 1;

/// The environment variables through which native code writes its runtime
/// outcome. The host's shared runtime must not write one in the program's
/// place: the host reports the outcome itself.
const NATIVE_OUTCOME_CHANNELS: [&str; 4] = [
    "DORIA_RUNTIME_OUTCOME_V2",
    "DORIA_RUNTIME_OUTCOME_V3",
    "DORIA_RUNTIME_OUTCOME_V4",
    "DORIA_RUNTIME_OUTCOME_V5",
];

static HOST_EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

/// Names the executable that hosts the interpreter's runs of programs with
/// unsafe code: one built from this compiler whose `main` hands the
/// [`HOST_COMMAND`] arguments to [`serve_host`]. The `doriac` executable
/// names itself; a test names the `doriac` Cargo built with it. Returns
/// false when an executable was named already, which stays the host.
pub fn set_host_executable(path: PathBuf) -> bool {
    HOST_EXECUTABLE.set(path).is_ok()
}

/// Whether `program` runs in a host process of its own: whether it has a
/// native companion library.
pub(super) fn needs_host(program: &mir::Program) -> bool {
    !program.companion.is_empty()
}

/// Where the interpreter sends the program's standard output and error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Streams {
    /// Captured in memory and returned with the interpreter's output.
    Captured,
    /// The host process's own standard streams, written as the program
    /// writes and read as the program reads.
    Host,
}

/// One standard stream of the host process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostStream {
    Input,
    Output,
    Error,
}

/// Runs `f` with the host process's standard stream as a file, without
/// Rust's buffering, so each write reaches the descriptor at once and a
/// read takes no more than it asks for. The file does not own the stream.
fn with_stream<R>(stream: HostStream, f: impl FnOnce(&mut File) -> R) -> R {
    #[cfg(unix)]
    let file = {
        use std::os::fd::{AsRawFd, FromRawFd};
        let descriptor = match stream {
            HostStream::Input => std::io::stdin().as_raw_fd(),
            HostStream::Output => std::io::stdout().as_raw_fd(),
            HostStream::Error => std::io::stderr().as_raw_fd(),
        };
        // SAFETY: the standard descriptors stay open for the process's
        // life, and `ManuallyDrop` never closes them.
        unsafe { File::from_raw_fd(descriptor) }
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        let handle = match stream {
            HostStream::Input => std::io::stdin().as_raw_handle(),
            HostStream::Output => std::io::stdout().as_raw_handle(),
            HostStream::Error => std::io::stderr().as_raw_handle(),
        };
        // SAFETY: the standard handles stay open for the process's life,
        // and `ManuallyDrop` never closes them.
        unsafe { File::from_raw_handle(handle) }
    };
    f(&mut ManuallyDrop::new(file))
}

/// The program's standard output or error.
#[derive(Debug)]
pub(super) enum OutputSink {
    Captured(Vec<u8>),
    /// Written to the host's stream. The first write that failed stops the
    /// program the way the runtime stops a native one.
    Host {
        stream: HostStream,
        failure: Option<MirIoWriteFailure>,
    },
}

impl OutputSink {
    pub(super) fn new(streams: Streams, stream: HostStream) -> Self {
        match streams {
            Streams::Captured => Self::Captured(Vec::new()),
            Streams::Host => Self::Host {
                stream,
                failure: None,
            },
        }
    }

    pub(super) fn extend_from_slice(&mut self, bytes: &[u8]) {
        match self {
            Self::Captured(captured) => captured.extend_from_slice(bytes),
            Self::Host { stream, failure } => {
                if failure.is_some() || bytes.is_empty() {
                    return;
                }
                if let Err(error) = with_stream(*stream, |file| file.write_all(bytes)) {
                    *failure = Some(if error.kind() == std::io::ErrorKind::BrokenPipe {
                        MirIoWriteFailure::BrokenPipe
                    } else {
                        MirIoWriteFailure::Other
                    });
                }
            }
        }
    }

    /// What is captured and not written anywhere yet: everything for
    /// captured output, nothing for a host stream.
    pub(super) fn captured(&self) -> Vec<u8> {
        match self {
            Self::Captured(captured) => captured.clone(),
            Self::Host { .. } => Vec::new(),
        }
    }

    /// The first failed write to the host's stream, once.
    pub(super) fn take_failure(&mut self) -> Option<MirIoWriteFailure> {
        match self {
            Self::Captured(_) => None,
            Self::Host { failure, .. } => failure.take(),
        }
    }
}

/// Reads up to `length` more bytes of the host's standard input onto the
/// end of `input`, in one read as the runtime's device layer does. Returns
/// the count, 0 at the end of input. A read the platform refuses ends the
/// input too: the host's input is a pipe its caller feeds and closes.
pub(super) fn read_input(input: &mut Vec<u8>, length: usize) -> usize {
    let start = input.len();
    input.resize(start + length, 0);
    let read = loop {
        match with_stream(HostStream::Input, |file| file.read(&mut input[start..])) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            result => break result.unwrap_or(0),
        }
    };
    input.truncate(start + read);
    read
}

/// How much standard input an operation needs before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InputDemand {
    /// A whole line: input up to a line feed, or to the end of input.
    Line,
    /// Everything up to the end of input.
    All,
    /// One read of at most this many bytes when nothing is waiting, as a
    /// raw transfer into a region makes.
    Read(usize),
}

/// The size of each read a line takes, the runtime line reader's own.
const LINE_READ_SIZE: usize = 4096;

impl super::Interpreter<'_> {
    /// In a host process, reads standard input from the host's own stream
    /// until `demand` is met, as the native runtime reads it, so that C code
    /// sharing the stream sees the input native code would leave it. A
    /// program run in the compiler's process has its whole input already.
    pub(super) fn demand_input(&mut self, demand: InputDemand) {
        if self.streams != Streams::Host {
            return;
        }
        while !self.stdin_host_eof {
            let waiting = &self.stdin[self.stdin_cursor..];
            let length = match demand {
                InputDemand::Line if waiting.contains(&b'\n') => return,
                InputDemand::Line | InputDemand::All => LINE_READ_SIZE,
                InputDemand::Read(length) if length == 0 || !waiting.is_empty() => return,
                InputDemand::Read(length) => length,
            };
            if read_input(&mut self.stdin, length) == 0 {
                self.stdin_host_eof = true;
            }
            if matches!(demand, InputDemand::Read(_)) {
                return;
            }
        }
    }
}

/// The compiler build a request comes from and a host runs: a host runs a
/// program only for the build that validated it, since the MIR it receives
/// and the interpreter it runs are that build's.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CompilerIdentity {
    protocol: u32,
    version: String,
    revision: String,
}

impl CompilerIdentity {
    fn current() -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            version: crate::TOOLCHAIN_VERSION.to_string(),
            revision: crate::BUILD_COMMIT.to_string(),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Request {
    compiler: CompilerIdentity,
    program: mir::Program,
    limits: InterpreterLimits,
    /// Everything but standard input, which is the host's own.
    io: MirIo,
}

/// The part of a request every build reads the same way.
#[derive(serde::Deserialize)]
struct RequestHeader {
    compiler: CompilerIdentity,
}

/// What a host writes to its report file. It writes `Started` before the
/// program runs and replaces it with `Finished` when the program ends
/// through the interpreter. A report still at `Started` means the program
/// ended some other way, such as C code calling `exit`.
#[derive(serde::Serialize, serde::Deserialize)]
enum Report {
    Started,
    Finished(Result<Outcome, InterpreterError>),
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Outcome {
    exit_status: i32,
    runtime_diagnostic: Option<Diagnostic>,
    files: std::collections::BTreeMap<String, Vec<u8>>,
    trace: MirIoTrace,
}

/// A directory of its own for one host run, removed when the run ends.
struct RunDirectory(PathBuf);

impl RunDirectory {
    fn new() -> Result<Self, InterpreterError> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "doria-interpreter-host-{}-{}-{nonce}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).map_err(|error| {
            InterpreterError::new(format!(
                "the interpreter could not create its host directory `{}`: {error}",
                path.display()
            ))
        })?;
        Ok(Self(path))
    }
}

impl Drop for RunDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The executable that hosts runs of programs with unsafe code.
fn host_executable() -> Result<PathBuf, InterpreterError> {
    let Some(path) = HOST_EXECUTABLE.get() else {
        let mut error = InterpreterError::new(
            "the interpreter has no host executable for a program with unsafe code",
        );
        error.diagnostics = vec![Diagnostic::new(
            "B0001",
            "the debug interpreter runs a program with unsafe code in a host process, and no \
             host executable is registered",
            Span::default(),
        )
        .with_help(
            "run the program with `doriac compile --target debug`, or, in a program that \
             interprets Doria itself, register the `doriac` executable with \
             `doriac::mir_interpreter::set_host_executable` first",
        )];
        return Err(error);
    };
    if !path.is_file() {
        return Err(host_failed(
            path,
            "the executable does not exist".to_string(),
        ));
    }
    Ok(path.clone())
}

fn host_failed(executable: &Path, detail: String) -> InterpreterError {
    let mut error = InterpreterError::new(format!(
        "the interpreter host `{}` did not run the program: {detail}",
        executable.display()
    ));
    error.diagnostics = vec![Diagnostic::new(
        "B0001",
        format!(
            "the interpreter host `{}` did not run the program: {detail}",
            executable.display()
        ),
        Span::default(),
    )
    .with_help(
        "the host must be the same `doriac` build as the compiler that checked the program; \
         rebuild it with `cargo build -p doriac`, or reinstall the Doria toolchain",
    )];
    error
}

/// Runs `program` in a host process and rebuilds the output an in-process
/// run returns: the streams as the process wrote them, C output included,
/// and the outcome its report carries.
pub(super) fn run_in_host(
    program: &mir::Program,
    limits: InterpreterLimits,
    mut io: MirIo,
) -> Result<InterpreterIoOutput, InterpreterError> {
    let executable = host_executable()?;
    let directory = RunDirectory::new()?;
    let request_path = directory.0.join("request.json");
    let report_path = directory.0.join("report.json");
    let stdin = std::mem::take(&mut io.stdin);
    let files = io.files.clone();
    let request = Request {
        compiler: CompilerIdentity::current(),
        program: program.clone(),
        limits,
        io,
    };
    let encoded = serde_json::to_vec(&request).map_err(|error| {
        InterpreterError::new(format!(
            "the program could not be encoded for its host: {error}"
        ))
    })?;
    std::fs::write(&request_path, encoded).map_err(|error| {
        InterpreterError::new(format!(
            "the interpreter could not write `{}`: {error}",
            request_path.display()
        ))
    })?;
    let mut command = Command::new(&executable);
    command
        .arg(HOST_COMMAND)
        .arg(&request_path)
        .arg(&report_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for channel in NATIVE_OUTCOME_CHANNELS {
        command.env_remove(channel);
    }
    let mut child = command
        .spawn()
        .map_err(|error| host_failed(&executable, format!("it could not be started: {error}")))?;
    let mut input = child.stdin.take().expect("the host's input is piped");
    // The program reads its input as it runs, so it is written alongside
    // the reading of its output. A program that stops reading early
    // leaves the rest unread, which is not a failure.
    let feeder = std::thread::spawn(move || {
        let _ = input.write_all(&stdin);
    });
    let finished = child.wait_with_output().map_err(|error| {
        host_failed(
            &executable,
            format!("its output could not be read: {error}"),
        )
    })?;
    let _ = feeder.join();
    let report = std::fs::read(&report_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Report>(&bytes).ok());
    let stdout = finished.stdout;
    let stderr = finished.stderr;
    match report {
        Some(Report::Finished(Ok(outcome))) => {
            if finished.status.code() != Some(outcome.exit_status) {
                return Err(host_failed(
                    &executable,
                    format!(
                        "it reported exit status {} and ended with {}",
                        outcome.exit_status, finished.status
                    ),
                ));
            }
            Ok(InterpreterIoOutput {
                output: InterpreterOutput {
                    stdout,
                    stderr,
                    exit_status: outcome.exit_status,
                    runtime_diagnostic: outcome.runtime_diagnostic,
                },
                files: outcome.files,
                trace: outcome.trace,
            })
        }
        Some(Report::Finished(Err(error))) => Err(error),
        // The program ended outside the interpreter: C code ended the
        // process, or the shared runtime reported a panic raised off the
        // thread running Doria code, which the interpreter never receives.
        // Its status and streams are the program's; the files and trace
        // the interpreter kept ended with it.
        Some(Report::Started) => match finished.status.code() {
            Some(exit_status) => Ok(InterpreterIoOutput {
                output: InterpreterOutput {
                    stdout,
                    stderr,
                    exit_status,
                    runtime_diagnostic: None,
                },
                files,
                trace: MirIoTrace::default(),
            }),
            None => Err(InterpreterError::new(format!(
                "the program's host process ended without an exit status: {}\n{}",
                finished.status,
                String::from_utf8_lossy(&stderr)
            ))),
        },
        None => Err(host_failed(
            &executable,
            format!(
                "it ended with {} before it started the program{}",
                finished.status,
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {}", String::from_utf8_lossy(&stderr).trim_end())
                }
            ),
        )),
    }
}

static REPORT_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Writes the report through a sibling file renamed over it, so a reader
/// never sees a partial report.
fn write_report(report: &Report) {
    let Some(path) = REPORT_PATH.get() else {
        return;
    };
    let staged = path.with_extension("staged");
    let written = serde_json::to_vec(report)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&staged, bytes))
        .and_then(|()| std::fs::rename(&staged, path));
    if let Err(error) = written {
        let _ = with_stream(HostStream::Error, |file| {
            writeln!(
                file,
                "the interpreter host could not write its report `{}`: {error}",
                path.display()
            )
        });
        std::process::exit(HOST_FAILURE_STATUS);
    }
}

/// The shared runtime's process exit, `dr_v1_exit_process`, which ends a
/// native program after a panic: no cleanup runs and C's buffered output
/// is not written. The companion records it when it loads.
static RUNTIME_EXIT: OnceLock<unsafe extern "C" fn(i32) -> !> = OnceLock::new();

pub(super) fn record_runtime_exit(exit: unsafe extern "C" fn(i32) -> !) {
    let _ = RUNTIME_EXIT.set(exit);
}

/// How the host process ends once the program has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    /// The entry returned: the process exits as a C program's `main`
    /// returning does, writing what C buffered.
    Returned,
    /// The runtime ended the program, after a panic or a closed stream: the
    /// process ends at once, as the native runtime ends it.
    Runtime,
}

/// Ends the host process after the program ended: writes what is left of
/// its output, then the report, then exits as `ending` says.
pub(super) fn end(
    output: InterpreterOutput,
    files: std::collections::BTreeMap<String, Vec<u8>>,
    trace: MirIoTrace,
    ending: Ending,
) -> ! {
    let _ = with_stream(HostStream::Output, |file| file.write_all(&output.stdout));
    let _ = with_stream(HostStream::Error, |file| file.write_all(&output.stderr));
    let status = output.exit_status;
    write_report(&Report::Finished(Ok(Outcome {
        exit_status: status,
        runtime_diagnostic: output.runtime_diagnostic,
        files,
        trace,
    })));
    match (ending, RUNTIME_EXIT.get()) {
        // SAFETY: the shared runtime exports its exit with this signature.
        (Ending::Runtime, Some(exit)) => unsafe { exit(status) },
        _ => std::process::exit(status),
    }
}

/// Ends the host process after an interpreter failure.
pub(super) fn fail(error: InterpreterError) -> ! {
    write_report(&Report::Finished(Err(error)));
    std::process::exit(HOST_FAILURE_STATUS)
}

/// The hidden host command: `<executable> interpreter-host <request>
/// <report>`. Runs the requested program with this process's standard
/// streams as its own and never returns.
pub fn serve_host(arguments: &[OsString]) -> ! {
    let [request_path, report_path] = arguments else {
        let _ = with_stream(HostStream::Error, |file| {
            writeln!(
                file,
                "usage: doriac {HOST_COMMAND} <request> <report> (run by the debug interpreter)"
            )
        });
        std::process::exit(2);
    };
    let report_path = PathBuf::from(report_path);
    let _ = REPORT_PATH.set(report_path);
    let request = match std::fs::read(request_path) {
        Ok(request) => request,
        Err(error) => fail(InterpreterError::new(format!(
            "the interpreter host could not read its request `{}`: {error}",
            Path::new(request_path).display()
        ))),
    };
    // The identity is read on its own first: a request from another build
    // may not decode as this build's program.
    let current = CompilerIdentity::current();
    let sender = serde_json::from_slice::<RequestHeader>(&request)
        .map(|header| header.compiler)
        .ok();
    if sender.as_ref() != Some(&current) {
        let executable = std::env::current_exe().unwrap_or_default();
        let sender = sender.map_or_else(
            || "a compiler whose request it cannot read".to_string(),
            |sender| {
                format!(
                    "compiler {} ({}, protocol {})",
                    sender.version, sender.revision, sender.protocol
                )
            },
        );
        fail(host_failed(
            &executable,
            format!(
                "it is compiler {} ({}, protocol {}) and the program was checked by {sender}",
                current.version, current.revision, current.protocol,
            ),
        ));
    }
    let request = match serde_json::from_slice::<Request>(&request) {
        Ok(request) => request,
        Err(error) => fail(InterpreterError::new(format!(
            "the interpreter host could not decode its request `{}`: {error}",
            Path::new(request_path).display()
        ))),
    };
    write_report(&Report::Started);
    match super::execute(
        &request.program,
        request.limits,
        request.io,
        doria_time::monotonic_nanoseconds,
        Streams::Host,
    ) {
        Ok(execution) => end(
            execution.output.output,
            execution.output.files,
            execution.output.trace,
            execution.ending,
        ),
        Err(error) => fail(error),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_program_crosses_to_its_host_unchanged() {
        let source = "use Doria\\Std\\Ffi\\{Pointer, WritablePointer};

extern \"C\"
{
    /** @safety Any value but the least `int32`. */
    function abs(int32 $value): int32;
}

class Counter
{
    writable int $count = 0;
}

enum Reading
{
    case Value(int $amount);
    case Missing;
}

function describe(Reading $reading): string
{
    return match ($reading) {
        Reading::Value($amount) => \"value \" . $amount,
        Reading::Missing => \"missing\",
    };
}

function main(): void
{
    writable Counter $counter = new Counter();
    unsafe {
        writable int32 $value = -7;
        WritablePointer<int32> $pointer = WritablePointer::to($value);
        $pointer->write(abs($pointer->read()));
        $counter->count = Int64::from($value);
    }
    let $reading = Reading::Value($counter->count);
    echo describe($reading);
}
";
        let program = crate::lower_source_to_mir("host.doria", source.to_string())
            .unwrap_or_else(|diagnostics| panic!("{diagnostics:#?}"));
        assert!(super::needs_host(&program));
        let encoded = serde_json::to_vec(&program).expect("the program encodes");
        let decoded: crate::mir::Program =
            serde_json::from_slice(&encoded).expect("the program decodes");
        assert_eq!(decoded, program);
        // Every field, including those `PartialEq` leaves out.
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&program).unwrap()
        );
    }
}
