use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::backend::{BackendError, NativeProfile};
use crate::diagnostics::Diagnostic;
use crate::native_link::{LinkPlan, NativeLinking, WindowsSubsystem};
use crate::saved_results::SavedResultsFolders;
use crate::source::Span;
use crate::{codegen_cranelift, mir, runtime_artifact};

#[derive(Debug, Clone)]
pub struct NativePerformance {
    pub mir_validation: Duration,
    pub code_generation: Duration,
    pub runtime_selection: Duration,
    pub runtime_artifact: PathBuf,
    pub runtime: crate::runtime_artifact::RuntimeArtifact,
    pub linker: String,
    pub link_command: Vec<String>,
    pub linking: Duration,
    pub object_bytes: usize,
    pub native_code_bytes: u64,
    pub optimization: crate::mir_validation::OptimizationMetrics,
}

/// A linked executable and the runtime files its foreign libraries load,
/// which are placed beside it (Decision 0148 section 19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedExecutable {
    pub bytes: Vec<u8>,
    pub runtime_files: Vec<PathBuf>,
}

/// The executable of a program that links no native library.
pub fn generate_executable(
    program: &mir::Program,
    profile: NativeProfile,
) -> Result<Vec<u8>, BackendError> {
    generate_linked_executable(program, profile, &NativeLinking::default())
        .map(|executable| executable.bytes)
}

/// The executable of `program`, linking the native libraries its foreign
/// calls name from `linking` (Decision 0148 section 18).
pub fn generate_linked_executable(
    program: &mir::Program,
    profile: NativeProfile,
    linking: &NativeLinking,
) -> Result<LinkedExecutable, BackendError> {
    crate::mir_validation::validate_program(program)?;
    generate_validated_executable(program, profile, linking, None)
}

/// The executable of a program that has passed MIR validation.
pub(crate) fn generate_validated_executable(
    program: &mir::Program,
    profile: NativeProfile,
    linking: &NativeLinking,
    saved_results: Option<&SavedResultsFolders>,
) -> Result<LinkedExecutable, BackendError> {
    let plan = link_plan(program, linking)?;
    let hosting = runtime_artifact::RuntimeHosting::for_program(program);
    let runtime = runtime_artifact::locate(profile, hosting)?;
    let link = Link::start(&runtime.path, hosting, &plan)?;
    let objects = match profile {
        NativeProfile::Fast => vec![codegen_cranelift::lower_validated_mir_to_object(
            program,
            saved_results,
        )?],
        NativeProfile::Release => lower_release_objects(program, None, saved_results)?,
    };
    let (bytes, _, _) = link.finish(&objects)?;
    Ok(LinkedExecutable {
        bytes,
        runtime_files: plan.runtime_files,
    })
}

/// The link plan of `program` for the host target, which native code
/// generation targets.
fn link_plan(program: &mir::Program, linking: &NativeLinking) -> Result<LinkPlan, BackendError> {
    linking
        .resolve(program, crate::c_layout::CTarget::host())
        .map_err(BackendError::from_diagnostics)
}

pub(crate) fn generate_executable_with_performance(
    program: &mir::Program,
    profile: NativeProfile,
    linking: &NativeLinking,
    saved_results: Option<&SavedResultsFolders>,
) -> Result<(LinkedExecutable, NativePerformance), BackendError> {
    let started = Instant::now();
    crate::mir_validation::validate_program(program)?;
    let mir_validation = started.elapsed();
    let plan = link_plan(program, linking)?;

    let started = Instant::now();
    let hosting = runtime_artifact::RuntimeHosting::for_program(program);
    let runtime = runtime_artifact::locate(profile, hosting)?;
    let runtime_path = runtime.path.clone();
    let runtime_selection = started.elapsed();

    let started = Instant::now();
    let link = Link::start(&runtime_path, hosting, &plan)?;
    let link_start = started.elapsed();

    let started = Instant::now();
    let mut optimization = crate::mir_validation::OptimizationMetrics::default();
    let objects = match profile {
        NativeProfile::Fast => vec![
            codegen_cranelift::lower_validated_mir_to_object_with_metrics(
                program,
                Some(&mut optimization),
                saved_results,
            )?,
        ],
        NativeProfile::Release => {
            lower_release_objects(program, Some(&mut optimization), saved_results)?
        }
    };
    let code_generation = started.elapsed();
    // Reuse Cranelift's cross-platform object parser; never guess file offsets
    // or equate a linked runtime's size with generated Doria machine code.
    use cranelift_object::object::{Object, ObjectSection, SectionKind};
    let mut native_code_bytes = 0;
    for object in &objects {
        let object = cranelift_object::object::File::parse(object.as_slice()).map_err(|error| {
            BackendError::new(format!("cannot measure generated object: {error}"))
        })?;
        native_code_bytes += object
            .sections()
            .filter(|section| section.kind() == SectionKind::Text)
            .map(|section| section.size())
            .sum::<u64>();
    }

    let started = Instant::now();
    let (bytes, linker, link_command) = link.finish(&objects)?;
    let linking = link_start + started.elapsed();
    Ok((
        LinkedExecutable {
            bytes,
            runtime_files: plan.runtime_files,
        },
        NativePerformance {
            mir_validation,
            code_generation,
            runtime_selection,
            runtime_artifact: runtime_path,
            runtime,
            linker,
            link_command,
            linking,
            object_bytes: objects.iter().map(Vec::len).sum(),
            native_code_bytes,
            optimization,
        },
    ))
}

#[cfg(feature = "llvm-backend")]
fn lower_release_objects(
    program: &mir::Program,
    metrics: Option<&mut crate::mir_validation::OptimizationMetrics>,
    saved_results: Option<&SavedResultsFolders>,
) -> Result<Vec<Vec<u8>>, BackendError> {
    crate::codegen_llvm::lower_validated_mir_to_objects(program, metrics, saved_results)
}

#[cfg(not(feature = "llvm-backend"))]
fn lower_release_objects(
    _program: &mir::Program,
    _metrics: Option<&mut crate::mir_validation::OptimizationMetrics>,
    _saved_results: Option<&SavedResultsFolders>,
) -> Result<Vec<Vec<u8>>, BackendError> {
    Err(BackendError::new(
        "LLVM release support is not available in this doriac build\nhelp: rebuild doriac with the llvm-backend feature",
    ))
}

/// The link of one program, begun before its objects exist.
///
/// A linker spends most of a small link on its own start, so LLD starts while
/// machine code is still being generated and waits for the names of the
/// objects. Dropping an unfinished link stops it.
struct Link<'plan> {
    waiting: Option<WaitingLinker>,
    /// LLD and its arguments, where the program can be linked with it.
    direct: Option<(String, Vec<OsString>)>,
    folder: LinkFolder,
    runtime: &'plan Path,
    hosting: runtime_artifact::RuntimeHosting,
    plan: &'plan LinkPlan,
}

impl<'plan> Link<'plan> {
    fn start(
        runtime: &'plan Path,
        hosting: runtime_artifact::RuntimeHosting,
        plan: &'plan LinkPlan,
    ) -> Result<Self, BackendError> {
        let folder = LinkFolder::create()?;
        let direct = (env::var_os("CC").is_none() && plan.items.is_empty())
            .then(ElfToolchain::find)
            .flatten()
            .filter(|_| object_list(&[folder.0.as_path()]).is_some())
            .map(|toolchain| {
                let arguments = toolchain.arguments(runtime, &executable_path(&folder));
                (toolchain.linker, arguments)
            });
        // A system that refuses the process now may allow it once the threads
        // of code generation have ended.
        let waiting = (direct.clone())
            .and_then(|(linker, arguments)| WaitingLinker::start(linker, arguments).ok());
        Ok(Self {
            waiting,
            direct,
            folder,
            runtime,
            hosting,
            plan,
        })
    }

    /// The executable that `objects` make, its linker and the linker's
    /// command.
    fn finish(
        mut self,
        objects: &[Vec<u8>],
    ) -> Result<(Vec<u8>, String, Vec<String>), BackendError> {
        let mut paths = Vec::with_capacity(objects.len());
        for (index, object) in objects.iter().enumerate() {
            let path = (self.folder).file(&format!("program{index}"), object_extension());
            fs::write(&path, object)
                .map_err(|error| BackendError::new(format!("backend emission failure: {error}")))?;
            paths.push(path);
        }
        let executable = executable_path(&self.folder);
        let (linker, arguments) = match (self.waiting.take(), self.direct.take()) {
            (Some(waiting), _) => waiting.link(&paths)?,
            (None, Some((linker, arguments))) => {
                WaitingLinker::start(linker, arguments)?.link(&paths)?
            }
            (None, None) => invoke_linker(
                &self.folder,
                &paths,
                self.runtime,
                &executable,
                self.hosting,
                self.plan,
            )?,
        };
        let bytes = fs::read(&executable)
            .map_err(|error| BackendError::new(format!("backend emission failure: {error}")))?;
        let mut command = Vec::with_capacity(arguments.len() + 1);
        command.push(linker.clone());
        command.extend(arguments);
        Ok((bytes, linker, command))
    }
}

fn executable_path(folder: &LinkFolder) -> PathBuf {
    folder.file("program", executable_extension())
}

/// An LLD that reads the names of its objects from standard input.
struct WaitingLinker {
    /// `None` once the link has finished.
    process: Option<Child>,
    linker: String,
    arguments: Vec<OsString>,
}

impl WaitingLinker {
    fn start(linker: String, arguments: Vec<OsString>) -> Result<Self, BackendError> {
        let process = Command::new(&linker)
            .args(&arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| linker_did_not_start(&linker, &error.to_string(), false))?;
        Ok(Self {
            process: Some(process),
            linker,
            arguments,
        })
    }

    fn link(mut self, objects: &[PathBuf]) -> Result<(String, Vec<String>), BackendError> {
        let failure =
            |error: std::io::Error| BackendError::new(format!("linker/toolchain failure: {error}"));
        let list = object_list(objects).ok_or_else(|| {
            BackendError::new("linker/toolchain failure: an object's path cannot be listed")
        })?;
        let mut process = self.process.take().expect("a link finishes once");
        let mut input = process.stdin.take().expect("LLD reads a pipe");
        // A linker that has already stopped reports why itself.
        match input.write_all(&list) {
            Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
                self.process = Some(process);
                return Err(failure(error));
            }
            _ => drop(input),
        }
        let output = process.wait_with_output().map_err(failure)?;
        linker_result(
            std::mem::take(&mut self.linker),
            std::mem::take(&mut self.arguments),
            &output,
            false,
        )
    }
}

impl Drop for WaitingLinker {
    fn drop(&mut self) {
        if let Some(process) = &mut self.process {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// The linker script that names `objects`, or `None` if a path holds a
/// character that a name in a script cannot.
fn object_list(objects: &[impl AsRef<Path>]) -> Option<Vec<u8>> {
    let mut list = b"INPUT(".to_vec();
    for object in objects {
        let name = object.as_ref().as_os_str().as_encoded_bytes();
        if name.iter().any(|byte| matches!(byte, b'"' | b'\n')) {
            return None;
        }
        list.push(b'"');
        list.extend_from_slice(name);
        list.extend_from_slice(b"\" ");
    }
    list.extend_from_slice(b")\n");
    Some(list)
}

/// More objects than this are named in a file. Windows allows 32,767
/// characters on a command line, which a few hundred paths can exceed.
const OBJECTS_ON_COMMAND_LINE: usize = 64;

/// The linker arguments that name `objects`. `msvc` is how the linker reads
/// a file of arguments.
fn object_arguments(
    folder: &LinkFolder,
    objects: &[PathBuf],
    msvc: bool,
) -> Result<Vec<OsString>, BackendError> {
    if objects.len() <= OBJECTS_ON_COMMAND_LINE {
        return Ok(objects.iter().map(OsString::from).collect());
    }
    let mut list = String::new();
    for object in objects {
        let path = object.to_str().ok_or_else(|| {
            BackendError::new("backend emission failure: a temporary path is not Unicode")
        })?;
        list.push('"');
        for character in path.chars() {
            if !msvc && matches!(character, '"' | '\\') {
                list.push('\\');
            }
            list.push(character);
        }
        list.push_str("\"\n");
    }
    // MSVC reads other files in the system's own encoding.
    let list = match msvc {
        true => (list.encode_utf16()).fold(vec![0xff, 0xfe], |mut bytes, unit| {
            bytes.extend(unit.to_le_bytes());
            bytes
        }),
        false => list.into_bytes(),
    };
    let path = folder.file("objects", "txt");
    fs::write(&path, list)
        .map_err(|error| BackendError::new(format!("backend emission failure: {error}")))?;
    let mut argument = OsString::from("@");
    argument.push(path);
    Ok(vec![argument])
}

fn invoke_linker(
    folder: &LinkFolder,
    objects: &[PathBuf],
    runtime_path: &Path,
    executable_path: &Path,
    hosting: runtime_artifact::RuntimeHosting,
    plan: &LinkPlan,
) -> Result<(String, Vec<String>), BackendError> {
    // Cranelift emits a host object from MIR, then the host toolchain links it.
    // Doria does not generate C source or use C semantics as an oracle.
    let cc_is_set = env::var_os("CC").is_some();
    let msvc_host = cfg!(all(windows, target_env = "msvc"));
    let linker = env::var("CC").unwrap_or_else(|_| default_linker(msvc_host).to_string());
    let msvc =
        cfg!(windows) && ((msvc_host && !cc_is_set) || is_msvc_style_compiler_driver(&linker));
    let arguments = linker_arguments(
        &linker,
        cc_is_set,
        cfg!(windows),
        msvc_host,
        LinkInputs {
            objects: &object_arguments(folder, objects, msvc)?,
            runtime: runtime_path,
            executable: executable_path,
            hosting,
            foreign: plan,
        },
    );
    run_linker(linker, arguments, cc_is_set, msvc_host)
}

/// LLD and the C startup files of an x86-64 GNU/Linux host. A program without
/// foreign libraries needs nothing else a compiler driver would find, and
/// calling LLD directly saves the driver's own work and its slower linker.
struct ElfToolchain {
    linker: String,
    libraries: PathBuf,
}

const ELF_LOADER: &str = "/lib64/ld-linux-x86-64.so.2";
const ELF_STARTUP: [&str; 3] = ["Scrt1.o", "crti.o", "crtn.o"];

impl ElfToolchain {
    /// The host's toolchain, or `None` where a compiler driver must link.
    fn find() -> Option<Self> {
        if !cfg!(all(
            target_os = "linux",
            target_env = "gnu",
            target_arch = "x86_64"
        )) || !Path::new(ELF_LOADER).is_file()
        {
            return None;
        }
        let linker = env::split_paths(&env::var_os("PATH")?)
            .map(|directory| directory.join("ld.lld"))
            .find(|linker| linker.is_file())?
            .into_os_string()
            .into_string()
            .ok()?;
        // Debian and its relatives, then Fedora and its relatives, then Arch.
        let libraries = ["/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib"]
            .map(PathBuf::from)
            .into_iter()
            .find(|directory| {
                ELF_STARTUP
                    .iter()
                    .chain(&["libc.so", "libm.so"])
                    .all(|file| directory.join(file).is_file())
            })?;
        Some(Self { linker, libraries })
    }

    /// The objects are named on standard input, in their place before the
    /// runtime.
    fn arguments(&self, runtime: &Path, executable: &Path) -> Vec<OsString> {
        let [entry, before, after] = ELF_STARTUP.map(|file| self.libraries.join(file));
        let mut search = OsString::from("-L");
        search.push(&self.libraries);
        // The objects of a program link faster without LLD's thread pool, which also aborts when the system refuses it a thread.
        let mut arguments = [
            "--threads=1",
            "-pie",
            "--hash-style=gnu",
            "--eh-frame-hdr",
            "--gc-sections",
            "-zrelro",
            "-znow",
            "--dynamic-linker",
            ELF_LOADER,
            "-o",
        ]
        .map(OsString::from)
        .to_vec();
        arguments.extend([executable.into(), entry.into(), before.into()]);
        arguments.extend(["/dev/stdin".into(), runtime.into(), search]);
        arguments.extend(["-lc".into(), "-lm".into(), after.into()]);
        arguments
    }
}

/// Runs `linker` with `arguments`, finding the Visual Studio environment
/// when the MSVC driver is not on the path.
#[cfg_attr(not(windows), allow(unused_variables))]
fn run_linker(
    linker: String,
    arguments: Vec<OsString>,
    cc_is_set: bool,
    msvc_host: bool,
) -> Result<(String, Vec<String>), BackendError> {
    let mut command = Command::new(&linker);
    command.args(&arguments);

    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            #[cfg(windows)]
            if error.kind() == std::io::ErrorKind::NotFound
                && msvc_host
                && !cc_is_set
                && is_msvc_style_compiler_driver(&linker)
            {
                match invoke_with_discovered_msvc(&linker, &arguments) {
                    Ok(Some(output)) => output,
                    Ok(None) => {
                        return Err(linker_did_not_start(&linker, &error.to_string(), cc_is_set));
                    }
                    Err(discovery_error) => {
                        return Err(linker_did_not_start(
                            &linker,
                            &format!(
                                "{error}\nVisual Studio toolchain discovery also failed: {discovery_error}"
                            ),
                            cc_is_set,
                        ));
                    }
                }
            } else {
                return Err(linker_did_not_start(&linker, &error.to_string(), cc_is_set));
            }

            #[cfg(not(windows))]
            return Err(linker_did_not_start(&linker, &error.to_string(), cc_is_set));
        }
    };

    linker_result(linker, arguments, &output, cc_is_set)
}

/// The linker and its command, or what it reported when it failed.
fn linker_result(
    linker: String,
    arguments: Vec<OsString>,
    output: &Output,
    cc_is_set: bool,
) -> Result<(String, Vec<String>), BackendError> {
    if output.status.success() {
        return Ok((
            linker,
            arguments
                .into_iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect(),
        ));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let details = [stderr.trim(), stdout.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    // macOS has a `cc` that only reports that the developer tools are missing.
    if cfg!(target_os = "macos") && details.starts_with("xcode-select:") {
        return Err(linker_did_not_start(&linker, &details, cc_is_set));
    }
    let failure = format!(
        "linker/toolchain failure: `{linker}` exited with status {}",
        output.status
    );
    // The reason may stand below the lines that say where the linker looked.
    const SHOWN_LINES: usize = 8;
    let (message, summary) = if details.is_empty() {
        (failure.clone(), failure)
    } else {
        let shown = details.lines().take(SHOWN_LINES).collect::<Vec<_>>();
        (format!("{failure}\n{details}"), shown.join("\n"))
    };
    Err(linker_error(
        message,
        "Linking Failed",
        "The program passed language checking, but the system linker could not join its parts into an executable.",
        summary,
        "run the command again with `DORIA_DIAGNOSTIC_DEBUG=1` to see everything the linker reported",
    ))
}

/// The linker is a separate program from the operating system's vendor, so a
/// machine without it is told how to install it.
fn linker_did_not_start(linker: &str, reason: &str, cc_is_set: bool) -> BackendError {
    let help = if cc_is_set {
        "set the `CC` environment variable to a linker that is installed, or remove it to use the system's own"
    } else if cfg!(windows) {
        "install the Visual Studio C++ Build Tools: `winget install Microsoft.VisualStudio.2022.BuildTools --override \"--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended\"`"
    } else if cfg!(target_os = "macos") {
        "install the Xcode Command Line Tools: `xcode-select --install`"
    } else {
        "install GCC: `sudo apt-get install gcc libc6-dev` on Debian and Ubuntu, `sudo dnf install gcc` on Fedora, `sudo pacman -S gcc` on Arch, `sudo zypper install gcc` on openSUSE"
    };
    linker_error(
        format!("linker/toolchain failure: failed to run `{linker}`: {reason}"),
        "Linker Could Not Be Started",
        "The program passed language checking. Doria uses the operating system's linker to finish an executable, and that linker could not be started.",
        format!(
            "`{linker}`: {}",
            reason.lines().next().unwrap_or("no reason was given")
        ),
        help,
    )
}

fn linker_error(
    message: String,
    title: &str,
    explanation: &str,
    note: String,
    help: &str,
) -> BackendError {
    BackendError::from_diagnostics(vec![Diagnostic::new("B0001", message, Span::default())
        .with_title(title)
        .with_explanation(explanation)
        .with_note(note)
        .with_help(help)])
}

#[cfg(windows)]
fn invoke_with_discovered_msvc(
    linker: &str,
    arguments: &[OsString],
) -> Result<Option<Output>, String> {
    let Some(environment) = discover_msvc_environment()? else {
        return Ok(None);
    };
    let executable = executable_from_environment(linker, &environment)
        .ok_or_else(|| format!("`{linker}` was absent from the discovered Visual Studio PATH"))?;

    let mut command = Command::new(&executable);
    command.args(arguments).envs(environment);
    command.output().map(Some).map_err(|error| {
        format!(
            "failed to run discovered linker `{}`: {error}",
            executable.display()
        )
    })
}

#[cfg(windows)]
fn executable_from_environment(
    executable: &str,
    environment: &[(OsString, OsString)],
) -> Option<PathBuf> {
    environment
        .iter()
        .find(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case("PATH"))
        .and_then(|(_, path)| {
            env::split_paths(path)
                .map(|directory| directory.join(executable))
                .find(|candidate| candidate.is_file())
        })
}

#[cfg(windows)]
fn discover_msvc_environment() -> Result<Option<Vec<(OsString, OsString)>>, String> {
    let Some(vsdevcmd) = locate_vsdevcmd()? else {
        return Ok(None);
    };
    let architecture = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    let command_line = format!(
        "call \"{}\" -no_logo -arch={architecture} -host_arch={architecture} >nul && set",
        vsdevcmd.display()
    );
    let command_interpreter = env::var_os("COMSPEC").unwrap_or_else(|| OsString::from("cmd.exe"));
    let mut command = Command::new(command_interpreter);
    command.args(["/d", "/u", "/c"]).raw_arg(&command_line);
    let output = command
        .output()
        .map_err(|error| format!("failed to query `{}`: {error}", vsdevcmd.display()))?;

    if !output.status.success() {
        let stderr = decode_utf16le(&output.stderr)
            .unwrap_or_else(|_| String::from_utf8_lossy(&output.stderr).into_owned());
        return Err(format!(
            "`{}` exited with status {}{}{}",
            vsdevcmd.display(),
            output.status,
            if stderr.trim().is_empty() { "" } else { ": " },
            stderr.trim()
        ));
    }

    parse_utf16le_environment(&output.stdout).map(Some)
}

#[cfg(windows)]
fn locate_vsdevcmd() -> Result<Option<PathBuf>, String> {
    if let Some(install_dir) = env::var_os("VSINSTALLDIR") {
        let candidate = PathBuf::from(install_dir)
            .join("Common7")
            .join("Tools")
            .join("VsDevCmd.bat");
        if candidate.is_file() {
            return Ok(Some(candidate));
        }
    }

    let mut vswhere_candidates = Vec::new();
    for variable in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Some(program_files) = env::var_os(variable) else {
            continue;
        };
        let candidate = PathBuf::from(program_files)
            .join("Microsoft Visual Studio")
            .join("Installer")
            .join("vswhere.exe");
        if !vswhere_candidates.contains(&candidate) {
            vswhere_candidates.push(candidate);
        }
    }

    let required_component = if cfg!(target_arch = "aarch64") {
        "Microsoft.VisualStudio.Component.VC.Tools.ARM64"
    } else {
        "Microsoft.VisualStudio.Component.VC.Tools.x86.x64"
    };
    for vswhere in vswhere_candidates {
        if !vswhere.is_file() {
            continue;
        }
        let output = Command::new(&vswhere)
            .args([
                "-latest",
                "-products",
                "*",
                "-requires",
                required_component,
                "-property",
                "installationPath",
            ])
            .output()
            .map_err(|error| format!("failed to run `{}`: {error}", vswhere.display()))?;
        if !output.status.success() {
            continue;
        }
        let installation = String::from_utf8_lossy(&output.stdout);
        let Some(installation) = installation.lines().find(|line| !line.trim().is_empty()) else {
            continue;
        };
        let candidate = PathBuf::from(installation.trim())
            .join("Common7")
            .join("Tools")
            .join("VsDevCmd.bat");
        if candidate.is_file() {
            return Ok(Some(candidate));
        }
    }

    Ok(None)
}

#[cfg(windows)]
fn parse_utf16le_environment(bytes: &[u8]) -> Result<Vec<(OsString, OsString)>, String> {
    let text = decode_utf16le(bytes)?;

    Ok(text
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once('=')?;
            (!name.is_empty()).then(|| (OsString::from(name), OsString::from(value)))
        })
        .collect())
}

#[cfg(windows)]
fn decode_utf16le(bytes: &[u8]) -> Result<String, String> {
    if !bytes.len().is_multiple_of(2) {
        return Err("Visual Studio environment output was not valid UTF-16LE".to_string());
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let mut words = pairs
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    if words.first() == Some(&0xfeff) {
        words.remove(0);
    }
    String::from_utf16(&words)
        .map_err(|error| format!("Visual Studio environment output was not valid UTF-16: {error}"))
}

/// A folder of its own for one link, removed when the link ends.
///
/// A linker can record the name of the file it writes: a macOS code signature
/// and a Windows library both do. The folder is what differs between links, so
/// the files in it have fixed names and equal input gives equal bytes.
struct LinkFolder(PathBuf);

impl LinkFolder {
    fn create() -> Result<Self, BackendError> {
        let path = unique_temporary_path();
        fs::create_dir(&path)
            .map_err(|error| BackendError::new(format!("backend emission failure: {error}")))?;
        Ok(Self(path))
    }

    fn file(&self, name: &str, extension: &str) -> PathBuf {
        self.0.join(name).with_extension(extension)
    }
}

impl Drop for LinkFolder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unique_temporary_path() -> PathBuf {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    env::temp_dir().join(format!(
        "doriac-native-{}-{nanos}-{sequence}",
        std::process::id()
    ))
}

fn object_extension() -> &'static str {
    if cfg!(windows) {
        "obj"
    } else {
        "o"
    }
}

fn executable_extension() -> &'static str {
    if cfg!(windows) {
        "exe"
    } else {
        "out"
    }
}

fn default_linker(msvc_host: bool) -> &'static str {
    if msvc_host {
        "cl.exe"
    } else {
        "cc"
    }
}

/// What one executable link combines: the generated object, the selected
/// runtime archive and the C runtime it is hosted by, the foreign link
/// inputs, and the output.
#[derive(Debug, Clone, Copy)]
struct LinkInputs<'a> {
    objects: &'a [OsString],
    runtime: &'a Path,
    executable: &'a Path,
    hosting: runtime_artifact::RuntimeHosting,
    foreign: &'a LinkPlan,
}

/// Makes Microsoft's linker stamp its output with a hash of the content where
/// it would write the time, so equal input gives equal bytes.
const MSVC_REPRODUCIBLE: &str = "/Brepro";

/// The same for Windows links through a driver with Unix-style options. A GNU
/// linker leaves the time out.
fn driver_reproducible(msvc_host: bool) -> OsString {
    OsString::from(if msvc_host {
        format!("-Wl,{MSVC_REPRODUCIBLE}")
    } else {
        "-Wl,--no-insert-timestamp".to_string()
    })
}

fn linker_arguments(
    linker: &str,
    cc_is_set: bool,
    windows: bool,
    msvc_host: bool,
    inputs: LinkInputs<'_>,
) -> Vec<OsString> {
    let LinkInputs {
        objects,
        runtime: runtime_path,
        executable: executable_path,
        hosting,
        foreign,
    } = inputs;
    let subsystem = match foreign.windows_subsystem {
        WindowsSubsystem::Console => "/SUBSYSTEM:CONSOLE",
        WindowsSubsystem::Gui => "/SUBSYSTEM:WINDOWS",
    };
    let program = (objects.iter().cloned()).chain([runtime_path.into()]);
    let msvc_driver =
        windows && ((msvc_host && !cc_is_set) || is_msvc_style_compiler_driver(linker));
    if msvc_driver && hosting == runtime_artifact::RuntimeHosting::CrtHosted {
        // A program with foreign code links the C runtime and enters
        // through its startup, which calls `main` and leaves through the
        // CRT's exit (Decision 0148 section 20): the Universal CRT
        // dynamically (`ucrt.lib` in place of the static `libucrt.lib` that
        // `libcmt.lib` names), so clean machines need no redistributable,
        // and the startup code and vcruntime statically. The runtime archive
        // is the CRT-hosted one, which defines none of the CRT's symbols.
        let mut arguments = vec![OsString::from("/nologo")];
        arguments.extend(program);
        arguments.extend([
            OsString::from(format!("/Fe:{}", executable_path.display())),
            OsString::from("/link"),
            OsString::from(MSVC_REPRODUCIBLE),
            OsString::from(subsystem),
        ]);
        // The GUI subsystem's default entry is `WinMainCRTStartup`, which
        // calls `WinMain`; Doria's entry is `main` on either subsystem.
        if foreign.windows_subsystem == WindowsSubsystem::Gui {
            arguments.push(OsString::from("/ENTRY:mainCRTStartup"));
        }
        arguments.extend(
            [
                "libcmt.lib",
                "libvcruntime.lib",
                "ucrt.lib",
                "/NODEFAULTLIB:libucrt.lib",
                "kernel32.lib",
                "shell32.lib",
                "bcrypt.lib",
            ]
            .map(OsString::from),
        );
        arguments.extend(foreign.msvc_arguments());
        return arguments;
    }
    if msvc_driver {
        // Cranelift-generated objects do not carry MSVC /DEFAULTLIB directives.
        // Make Doria's process wrapper the executable entrypoint instead of
        // relying on CRT startup. On normal completion the wrapper calls
        // dr_v1_exit_process, so Windows does not rely on return-from-entrypoint
        // behavior to preserve the Doria process status.
        // doria-rt owns the small MSVC support surface used by generated code,
        // including LLVM's x86-64 stack-probe helper, so no C runtime is linked.
        let mut arguments = vec![OsString::from("/nologo")];
        arguments.extend(program);
        arguments.extend([
            OsString::from(format!("/Fe:{}", executable_path.display())),
            OsString::from("/link"),
            OsString::from(MSVC_REPRODUCIBLE),
            OsString::from("/ENTRY:main"),
            OsString::from(subsystem),
            OsString::from("kernel32.lib"),
            // `doria_rt.lib` is a staticlib, so it carries archived objects
            // without the crate metadata that records a `#[link]` dependency.
            // The entry glue's `CommandLineToArgvW` therefore has to be named
            // here; shell32 is not in the default library set.
            OsString::from("shell32.lib"),
            OsString::from("bcrypt.lib"),
        ]);
        return arguments;
    }

    let mut arguments = program.collect::<Vec<_>>();
    arguments.extend([OsString::from("-o"), OsString::from(executable_path)]);
    arguments.extend(foreign.driver_arguments(crate::c_layout::CTarget::host()));
    if windows {
        arguments.push(OsString::from("-lshell32"));
        arguments.push(OsString::from("-lbcrypt"));
        arguments.push(driver_reproducible(msvc_host));
    } else if cfg!(target_os = "linux") {
        arguments.push(OsString::from("-Wl,--gc-sections"));
    } else if cfg!(target_os = "macos") {
        arguments.push(OsString::from("-Wl,-dead_strip"));
    }
    arguments
}

/// The file extension of a platform shared library.
pub(crate) fn shared_library_extension() -> &'static str {
    if cfg!(windows) {
        "dll"
    } else if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    }
}

/// Links `object_bytes` into a platform shared library (Decision 0148
/// section 23's native shared-library artifact): its exported entries, the
/// foreign link inputs of `plan`, and a dynamic dependency on the hosted
/// shared runtime `runtime`, which the library finds at `runtime_directory`
/// relative to itself. The library names itself `file_name`, the name it is
/// published under, never the temporary path it links at. Returns the
/// library's bytes.
pub(crate) fn link_shared_library(
    object_bytes: &[u8],
    runtime: &Path,
    runtime_directory: &Path,
    file_name: &str,
    plan: &LinkPlan,
) -> Result<Vec<u8>, BackendError> {
    let folder = LinkFolder::create()?;
    let object_path = folder.file("library", object_extension());
    let library_path = folder.0.join(file_name);
    let import_path = folder.file("runtime", "lib");
    let definition_path = folder.file("runtime", "def");
    fs::write(&object_path, object_bytes)
        .map_err(|error| BackendError::new(format!("backend emission failure: {error}")))?;
    let cc_is_set = env::var_os("CC").is_some();
    let msvc_host = cfg!(all(windows, target_env = "msvc"));
    let linker = env::var("CC").unwrap_or_else(|_| default_linker(msvc_host).to_string());
    let msvc_driver =
        cfg!(windows) && ((msvc_host && !cc_is_set) || is_msvc_style_compiler_driver(&linker));
    let runtime_folder = runtime.parent().unwrap_or(Path::new("."));
    let mut arguments = Vec::new();
    if msvc_driver {
        // MSVC links a DLL against an import library; the runtime ships
        // only its DLL, so one is made from the symbols the object
        // imports from it.
        write_runtime_import_library(object_bytes, runtime, &definition_path, &import_path)?;
        arguments.extend([
            OsString::from("/nologo"),
            OsString::from("/LD"),
            object_path.as_os_str().to_os_string(),
            OsString::from(format!("/Fe:{}", library_path.display())),
            OsString::from("/link"),
            OsString::from(MSVC_REPRODUCIBLE),
            import_path.as_os_str().to_os_string(),
        ]);
        arguments.extend(
            [
                "libcmt.lib",
                "libvcruntime.lib",
                "ucrt.lib",
                "/NODEFAULTLIB:libucrt.lib",
                "kernel32.lib",
            ]
            .map(OsString::from),
        );
        arguments.extend(plan.msvc_arguments());
    } else {
        let target = crate::c_layout::CTarget::host();
        arguments.push(object_path.as_os_str().to_os_string());
        arguments.push(OsString::from(if cfg!(target_os = "macos") {
            "-dynamiclib"
        } else {
            "-shared"
        }));
        arguments.push(OsString::from("-o"));
        arguments.push(library_path.as_os_str().to_os_string());
        let mut search = OsString::from("-L");
        search.push(runtime_folder);
        arguments.push(search);
        arguments.push(OsString::from("-ldoria_rt"));
        let origin = if cfg!(target_os = "macos") {
            "@loader_path"
        } else {
            "$ORIGIN"
        };
        if !cfg!(windows) {
            arguments.push(OsString::from(format!(
                "-Wl,-rpath,{origin}/{}",
                runtime_directory.display()
            )));
            arguments.push(OsString::from(if cfg!(target_os = "macos") {
                format!("-Wl,-install_name,@rpath/{file_name}")
            } else {
                format!("-Wl,-soname,{file_name}")
            }));
        } else {
            arguments.push(driver_reproducible(msvc_host));
        }
        arguments.extend(plan.driver_arguments(target));
    }
    run_linker(linker, arguments, cc_is_set, msvc_host)?;
    fs::read(&library_path)
        .map_err(|error| BackendError::new(format!("backend emission failure: {error}")))
}

/// Writes an import library for the shared runtime DLL `runtime` that
/// names every runtime symbol `object_bytes` imports.
fn write_runtime_import_library(
    object_bytes: &[u8],
    runtime: &Path,
    definition: &Path,
    import: &Path,
) -> Result<(), BackendError> {
    let name = runtime
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let text = runtime_import_definition(object_bytes, &name)?;
    fs::write(definition, text)
        .map_err(|error| BackendError::new(format!("backend emission failure: {error}")))?;
    run_linker(
        "lib.exe".to_string(),
        vec![
            OsString::from("/nologo"),
            OsString::from(format!("/def:{}", definition.display())),
            OsString::from(format!("/out:{}", import.display())),
            OsString::from("/machine:x64"),
        ],
        false,
        true,
    )
    .map(|_| ())
}

/// The module definition of the import library for the shared runtime DLL
/// `name`: every runtime symbol the COFF object `object_bytes` imports.
pub(crate) fn runtime_import_definition(
    object_bytes: &[u8],
    name: &str,
) -> Result<String, BackendError> {
    use cranelift_object::object::{Object, ObjectSymbol};
    let object = cranelift_object::object::File::parse(object_bytes)
        .map_err(|error| BackendError::new(format!("cannot read generated object: {error}")))?;
    // A runtime function is named itself; runtime data is reached through
    // its import slot (`native_abi::RuntimeDataAccess`), which the import
    // library defines for an export marked DATA.
    let slot = crate::native_abi::RuntimeDataAccess::ImportSlot.symbol("");
    let mut symbols = object
        .symbols()
        .filter(|symbol| symbol.is_undefined())
        .filter_map(|symbol| symbol.name().ok())
        .filter_map(|name| match name.strip_prefix(slot.as_str()) {
            Some(data) if data.starts_with("dr_") => Some(format!("{data} DATA")),
            None if name.starts_with("dr_") => Some(name.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    symbols.sort();
    symbols.dedup();
    let mut text = format!("LIBRARY {name}\nEXPORTS\n");
    for symbol in symbols {
        text.push_str(&format!("    {symbol}\n"));
    }
    Ok(text)
}

fn is_msvc_style_compiler_driver(linker: &str) -> bool {
    let Some(name) = Path::new(linker).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cl" | "cl.exe" | "clang-cl" | "clang-cl.exe"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_share_file_names_and_leave_nothing_behind() {
        let (first, second) = (LinkFolder::create().unwrap(), LinkFolder::create().unwrap());
        let (one, two) = (first.file("program", "o"), second.file("program", "o"));
        assert_ne!(one, two);
        assert_eq!(one.file_name(), two.file_name());
        fs::write(&one, []).unwrap();
        let folder = first.0.clone();
        drop(first);
        assert!(!folder.exists());
        assert!(second.0.exists());
    }

    #[test]
    fn direct_elf_link_names_startup_files_before_and_after_the_program() {
        let toolchain = ElfToolchain {
            linker: "/usr/bin/ld.lld".to_string(),
            libraries: PathBuf::from("/usr/lib64"),
        };
        let arguments = toolchain.arguments(Path::new("libdoria_rt.a"), Path::new("main"));
        let startup = |name: &str| toolchain.libraries.join(name).display().to_string();
        let position = |name: &str| {
            arguments
                .iter()
                .position(|argument| argument == name)
                .unwrap_or_else(|| panic!("no {name} in {arguments:?}"))
        };
        let order = [
            "main",
            &startup("Scrt1.o"),
            &startup("crti.o"),
            "/dev/stdin",
            "libdoria_rt.a",
            "-lc",
            "-lm",
            &startup("crtn.o"),
        ]
        .map(position);
        assert!(order.is_sorted(), "{arguments:?}");
        assert_eq!(position("--dynamic-linker") + 1, position(ELF_LOADER));
    }

    #[test]
    fn a_waiting_linker_is_given_every_object_in_order() {
        assert_eq!(
            object_list(&["/a b/0.o", "/a b/1.o"]).unwrap(),
            b"INPUT(\"/a b/0.o\" \"/a b/1.o\" )\n"
        );
        assert_eq!(object_list(&["/a\"b/0.o"]), None);
        assert_eq!(object_list(&["/a\nb/0.o"]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unfinished_link_leaves_no_process_and_no_files() {
        let linker = WaitingLinker::start("/bin/cat".to_string(), Vec::new()).unwrap();
        let process = PathBuf::from(format!("/proc/{}", linker.process.as_ref().unwrap().id()));
        assert!(process.exists());
        let folder = LinkFolder::create().unwrap();
        let path = folder.0.clone();
        let plan = LinkPlan::default();
        drop(Link {
            waiting: Some(linker),
            direct: None,
            folder,
            runtime: Path::new("libdoria_rt.a"),
            hosting: runtime_artifact::RuntimeHosting::CrtHosted,
            plan: &plan,
        });
        assert!(!process.exists());
        assert!(!path.exists());
    }

    #[test]
    fn a_link_refused_an_early_start_starts_later() {
        let Some(toolchain) = ElfToolchain::find() else {
            return;
        };
        let program = crate::lower_source_to_mir("m.doria", "function main(): void {}").unwrap();
        let object = codegen_cranelift::lower_validated_mir_to_object(&program, None).unwrap();
        let hosting = runtime_artifact::RuntimeHosting::for_program(&program);
        let runtime = runtime_artifact::locate(NativeProfile::Fast, hosting).unwrap();
        let plan = LinkPlan::default();
        let link = |early: bool| {
            let folder = LinkFolder::create().unwrap();
            let arguments = toolchain.arguments(&runtime.path, &executable_path(&folder));
            let direct = (toolchain.linker.clone(), arguments);
            let waiting =
                early.then(|| WaitingLinker::start(direct.0.clone(), direct.1.clone()).unwrap());
            Link {
                waiting,
                direct: Some(direct),
                folder,
                runtime: &runtime.path,
                hosting,
                plan: &plan,
            }
            .finish(std::slice::from_ref(&object))
            .unwrap()
            .0
        };
        assert_eq!(link(true), link(false));
    }

    #[cfg(unix)]
    #[test]
    fn a_waiting_linker_that_stops_early_reports_why() {
        let arguments = ["-c", "echo 'unknown option' >&2; exit 3"].map(OsString::from);
        let linker = WaitingLinker::start("/bin/sh".to_string(), arguments.to_vec()).unwrap();
        // More names than a pipe holds, so that the write cannot succeed.
        let objects = vec![PathBuf::from("/tmp/program.o"); 65_536];
        let error = linker.link(&objects).unwrap_err();
        assert!(
            error.message.contains("unknown option"),
            "{}",
            error.message
        );
        let missing = WaitingLinker::start("/missing/ld.lld".to_string(), Vec::new());
        assert!(missing.is_err());
    }

    #[test]
    fn many_objects_are_named_in_a_file() {
        let folder = LinkFolder::create().unwrap();
        let few = [PathBuf::from("a.o"), PathBuf::from("b.o")];
        assert_eq!(
            object_arguments(&folder, &few, false).unwrap(),
            ["a.o", "b.o"]
        );
        let many = vec![PathBuf::from("C:\\a b\\c.o"); 65];
        for msvc in [false, true] {
            let arguments = object_arguments(&folder, &many, msvc).unwrap();
            let [argument] = &arguments[..] else {
                panic!("{arguments:?}");
            };
            let path = argument.to_str().unwrap().strip_prefix('@').unwrap();
            let bytes = fs::read(path).unwrap();
            let (text, object) = if msvc {
                let units = (bytes.chunks(2)).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
                (
                    String::from_utf16(&units.collect::<Vec<_>>()).unwrap(),
                    r#""C:\a b\c.o""#,
                )
            } else {
                (String::from_utf8(bytes).unwrap(), r#""C:\\a b\\c.o""#)
            };
            let lines = text
                .trim_start_matches('\u{feff}')
                .lines()
                .collect::<Vec<_>>();
            assert_eq!(lines, vec![object; 65]);
        }
    }

    #[test]
    fn every_object_of_a_program_is_linked_before_the_runtime() {
        let objects = ["program0.o", "program1.o"].map(OsString::from);
        let (runtime, executable) = (Path::new("doria_rt.lib"), Path::new("main"));
        let driver = |name, clang_cl, windows| {
            linker_arguments(
                name,
                clang_cl,
                windows,
                windows,
                LinkInputs {
                    objects: &objects,
                    runtime,
                    executable,
                    hosting: runtime_artifact::RuntimeHosting::CrtHosted,
                    foreign: &LinkPlan::default(),
                },
            )
        };
        for arguments in [
            driver("cc", false, false),
            driver("cl.exe", false, true),
            driver("clang-cl.exe", true, true),
        ] {
            let inputs: Vec<&str> = arguments
                .iter()
                .map(|argument| argument.to_str().unwrap())
                .filter(|argument| argument.starts_with("program") || *argument == "doria_rt.lib")
                .collect();
            assert_eq!(
                inputs,
                ["program0.o", "program1.o", "doria_rt.lib"],
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn windows_default_uses_msvc_compiler_driver_arguments() {
        let args = linker_arguments(
            "cl.exe",
            false,
            true,
            true,
            LinkInputs {
                objects: &["main.obj".into()],
                runtime: Path::new("doria_rt.lib"),
                executable: Path::new("main.exe"),
                hosting: runtime_artifact::RuntimeHosting::Freestanding,
                foreign: &LinkPlan::default(),
            },
        );

        assert_eq!(
            args,
            vec![
                OsString::from("/nologo"),
                OsString::from("main.obj"),
                OsString::from("doria_rt.lib"),
                OsString::from("/Fe:main.exe"),
                OsString::from("/link"),
                OsString::from(MSVC_REPRODUCIBLE),
                OsString::from("/ENTRY:main"),
                OsString::from("/SUBSYSTEM:CONSOLE"),
                OsString::from("kernel32.lib"),
                OsString::from("shell32.lib"),
                OsString::from("bcrypt.lib"),
            ]
        );
    }

    #[test]
    fn windows_programs_with_foreign_code_link_the_hybrid_c_runtime() {
        let args = linker_arguments(
            "cl.exe",
            false,
            true,
            true,
            LinkInputs {
                objects: &["main.obj".into()],
                runtime: Path::new("doria_rt.lib"),
                executable: Path::new("main.exe"),
                hosting: runtime_artifact::RuntimeHosting::CrtHosted,
                foreign: &LinkPlan::default(),
            },
        );

        assert_eq!(
            args,
            vec![
                OsString::from("/nologo"),
                OsString::from("main.obj"),
                OsString::from("doria_rt.lib"),
                OsString::from("/Fe:main.exe"),
                OsString::from("/link"),
                OsString::from(MSVC_REPRODUCIBLE),
                OsString::from("/SUBSYSTEM:CONSOLE"),
                OsString::from("libcmt.lib"),
                OsString::from("libvcruntime.lib"),
                OsString::from("ucrt.lib"),
                OsString::from("/NODEFAULTLIB:libucrt.lib"),
                OsString::from("kernel32.lib"),
                OsString::from("shell32.lib"),
                OsString::from("bcrypt.lib"),
            ]
        );
    }

    #[test]
    fn windows_foreign_libraries_and_the_gui_subsystem_follow_the_c_runtime() {
        let foreign = LinkPlan {
            items: vec![
                crate::native_link::LinkItem::SearchPath(PathBuf::from("native")),
                crate::native_link::LinkItem::Library {
                    name: "zlib".to_string(),
                    mode: crate::native_link::LinkMode::Dynamic,
                },
            ],
            runtime_files: Vec::new(),
            windows_subsystem: WindowsSubsystem::Gui,
        };
        let args = linker_arguments(
            "cl.exe",
            false,
            true,
            true,
            LinkInputs {
                objects: &["main.obj".into()],
                runtime: Path::new("doria_rt.lib"),
                executable: Path::new("main.exe"),
                hosting: runtime_artifact::RuntimeHosting::CrtHosted,
                foreign: &foreign,
            },
        );

        assert_eq!(
            args,
            [
                "/nologo",
                "main.obj",
                "doria_rt.lib",
                "/Fe:main.exe",
                "/link",
                MSVC_REPRODUCIBLE,
                "/SUBSYSTEM:WINDOWS",
                "/ENTRY:mainCRTStartup",
                "libcmt.lib",
                "libvcruntime.lib",
                "ucrt.lib",
                "/NODEFAULTLIB:libucrt.lib",
                "kernel32.lib",
                "shell32.lib",
                "bcrypt.lib",
                "/LIBPATH:native",
                "zlib.lib",
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn windows_clang_cl_uses_msvc_compiler_driver_arguments() {
        let args = linker_arguments(
            "clang-cl.exe",
            true,
            true,
            true,
            LinkInputs {
                objects: &["main.obj".into()],
                runtime: Path::new("doria_rt.lib"),
                executable: Path::new("main.exe"),
                hosting: runtime_artifact::RuntimeHosting::Freestanding,
                foreign: &LinkPlan::default(),
            },
        );

        assert_eq!(
            args,
            vec![
                OsString::from("/nologo"),
                OsString::from("main.obj"),
                OsString::from("doria_rt.lib"),
                OsString::from("/Fe:main.exe"),
                OsString::from("/link"),
                OsString::from(MSVC_REPRODUCIBLE),
                OsString::from("/ENTRY:main"),
                OsString::from("/SUBSYSTEM:CONSOLE"),
                OsString::from("kernel32.lib"),
                OsString::from("shell32.lib"),
                OsString::from("bcrypt.lib"),
            ]
        );
    }

    #[test]
    fn unix_style_compiler_driver_uses_dash_o() {
        let args = linker_arguments(
            "clang",
            true,
            true,
            true,
            LinkInputs {
                objects: &["main.obj".into()],
                runtime: Path::new("doria_rt.lib"),
                executable: Path::new("main.exe"),
                hosting: runtime_artifact::RuntimeHosting::Freestanding,
                foreign: &LinkPlan::default(),
            },
        );

        assert_eq!(
            args,
            vec![
                OsString::from("main.obj"),
                OsString::from("doria_rt.lib"),
                OsString::from("-o"),
                OsString::from("main.exe"),
                OsString::from("-lshell32"),
                OsString::from("-lbcrypt"),
                OsString::from("-Wl,/Brepro"),
            ]
        );
    }

    #[test]
    fn windows_gnu_default_uses_gnu_compiler_driver_arguments() {
        let args = linker_arguments(
            "cc",
            false,
            true,
            false,
            LinkInputs {
                objects: &["main.obj".into()],
                runtime: Path::new("libdoria_rt.a"),
                executable: Path::new("main.exe"),
                hosting: runtime_artifact::RuntimeHosting::Freestanding,
                foreign: &LinkPlan::default(),
            },
        );

        assert_eq!(
            args,
            vec![
                OsString::from("main.obj"),
                OsString::from("libdoria_rt.a"),
                OsString::from("-o"),
                OsString::from("main.exe"),
                OsString::from("-lshell32"),
                OsString::from("-lbcrypt"),
                OsString::from("-Wl,--no-insert-timestamp"),
            ]
        );
        assert_eq!(default_linker(false), "cc");
        assert_eq!(default_linker(true), "cl.exe");
    }

    #[cfg(windows)]
    #[test]
    fn visual_studio_environment_parser_preserves_values_and_skips_drive_entries() {
        let text = "PATH=C:\\Tools\r\nLIB=C:\\SDK=Preview\r\n=C:=C:\\repo\r\n";
        let bytes = text
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();

        assert_eq!(
            parse_utf16le_environment(&bytes).expect("parse environment"),
            vec![
                (OsString::from("PATH"), OsString::from("C:\\Tools")),
                (OsString::from("LIB"), OsString::from("C:\\SDK=Preview")),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn executable_lookup_uses_the_discovered_path_case_insensitively() {
        let temporary = unique_temporary_path();
        fs::create_dir(&temporary).expect("create executable probe directory");
        let executable = temporary.join("doriac-discovery-test.exe");
        fs::write(&executable, []).expect("write executable probe");
        let environment = vec![(OsString::from("Path"), temporary.clone().into_os_string())];

        assert_eq!(
            executable_from_environment("doriac-discovery-test.exe", &environment),
            Some(executable.clone())
        );

        fs::remove_dir_all(temporary).expect("remove executable probe directory");
    }

    #[cfg(windows)]
    #[test]
    fn installed_visual_studio_environment_contains_the_default_linker() {
        let environment = match discover_msvc_environment() {
            Ok(Some(environment)) => environment,
            Ok(None) => {
                eprintln!("Visual Studio C++ build tools are not installed; skipping discovery");
                return;
            }
            Err(error) => panic!("discover Visual Studio C++ build tools: {error}"),
        };

        assert!(
            executable_from_environment("cl.exe", &environment).is_some(),
            "the discovered Visual Studio PATH should contain cl.exe"
        );
    }
}
