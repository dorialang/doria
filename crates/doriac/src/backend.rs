use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::diagnostics::Diagnostic;
use crate::runtime_artifact::SharedRuntimeDependency;
use crate::source::Span;
use crate::{codegen_native, codegen_php, hir, mir, mir_interpreter, mir_lowering};

pub trait Backend {
    fn target(&self) -> BackendTarget;
    fn emit(&self, program: &hir::Program) -> Result<BackendOutput, BackendError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendOutput {
    Text {
        extension: String,
        contents: String,
    },
    TextWithRuntime {
        extension: String,
        contents: String,
        runtime: Box<SharedRuntimeDependency>,
    },
    /// PHP output of a program with unsafe regions: the generated PHP, the
    /// shared runtime it loads, and the native companion library its
    /// regions run in, built beside it as `<stem>.native.<ext>` with its
    /// sidecar when the output is published (Decision 0148 section 23).
    TextWithCompanion {
        extension: String,
        contents: String,
        runtime: Box<SharedRuntimeDependency>,
        companion: Box<CompanionBuild>,
    },
    Binary {
        extension: String,
        bytes: Vec<u8>,
    },
    Executable {
        extension: String,
        bytes: Vec<u8>,
        /// The runtime files of the native libraries it links, published
        /// beside it (Decision 0148 section 19).
        runtime_files: Vec<PathBuf>,
    },
    Artifact {
        path: PathBuf,
    },
}

/// What a host output builds its native companion library from: the
/// validated MIR of its program, the native profile and the link inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionBuild {
    pub program: mir::Program,
    pub profile: NativeProfile,
    pub linking: crate::native_link::NativeLinking,
}

/// Publish compiler output and its verified dependencies through one CLI/library boundary.
pub fn publish_output(out_path: &Path, output: BackendOutput) -> Result<(), BackendError> {
    let directory = out_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory).map_err(|error| {
        BackendError::new(format!("failed to create output directory: {error}"))
    })?;
    match output {
        BackendOutput::Text { contents, .. } => write_output(out_path, contents.as_bytes()),
        BackendOutput::TextWithRuntime {
            contents, runtime, ..
        } => {
            runtime.publish(directory)?;
            write_output(out_path, contents.as_bytes())
        }
        BackendOutput::TextWithCompanion {
            contents,
            runtime,
            companion,
            ..
        } => {
            runtime.publish(directory)?;
            let stem = out_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| {
                    BackendError::new(format!(
                        "the PHP output path `{}` has no file name for its companion library",
                        out_path.display()
                    ))
                })?;
            crate::native_companion::publish(
                &companion.program,
                companion.profile,
                &companion.linking,
                directory,
                stem,
            )?;
            write_output(out_path, contents.as_bytes())
        }
        BackendOutput::Binary { bytes, .. } => write_output(out_path, &bytes),
        BackendOutput::Executable {
            bytes,
            runtime_files,
            ..
        } => {
            for file in &runtime_files {
                publish_runtime_file(file, directory)?;
            }
            write_output(out_path, &bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut permissions = std::fs::metadata(out_path)
                    .map_err(|error| {
                        BackendError::new(format!("failed to read output permissions: {error}"))
                    })?
                    .permissions();
                permissions.set_mode(permissions.mode() | 0o111);
                std::fs::set_permissions(out_path, permissions).map_err(|error| {
                    BackendError::new(format!("failed to mark output executable: {error}"))
                })?;
            }
            Ok(())
        }
        BackendOutput::Artifact { path } => {
            std::fs::copy(path, out_path).map_err(|error| {
                BackendError::new(format!("failed to copy backend artifact: {error}"))
            })?;
            Ok(())
        }
    }
}

/// Replaces `path` by renaming a fully written sibling over it, never by
/// rewriting the existing file. A rewritten executable keeps its old file
/// identity, and macOS kills it at launch against the code signature it
/// cached for the previous contents; a renamed file is new. Readers also never
/// observe a partly written output. As with an in-place write, a symlinked
/// destination replaces the file it points to, and an existing file's
/// permissions carry over.
/// Copies a native library's runtime file into the executable's directory,
/// where the executable loads it.
pub(crate) fn publish_runtime_file(file: &Path, directory: &Path) -> Result<(), BackendError> {
    let name = file.file_name().ok_or_else(|| {
        BackendError::new(format!(
            "runtime file `{}` has no file name",
            file.display()
        ))
    })?;
    let destination = directory.join(name);
    if std::fs::canonicalize(file).ok() == std::fs::canonicalize(&destination).ok()
        && destination.exists()
    {
        return Ok(());
    }
    let bytes = std::fs::read(file).map_err(|error| {
        BackendError::new(format!(
            "failed to read runtime file `{}`: {error}",
            file.display()
        ))
    })?;
    write_output(&destination, &bytes)
}

fn write_output(path: &Path, bytes: &[u8]) -> Result<(), BackendError> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let destination = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    };
    let name = destination
        .file_name()
        .ok_or_else(|| BackendError::new("output path has no file name"))?;
    let temporary = destination.with_file_name(format!(
        ".{}.doria-{}-{}",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let existing = std::fs::metadata(&destination)
        .ok()
        .map(|metadata| metadata.permissions());
    let written = std::fs::write(&temporary, bytes)
        .and_then(|()| match existing {
            Some(permissions) => std::fs::set_permissions(&temporary, permissions),
            None => Ok(()),
        })
        .and_then(|()| std::fs::rename(&temporary, &destination));
    written.map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        BackendError::new(format!(
            "failed to write output file {}: {error}",
            path.display()
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    pub message: String,
    pub diagnostics: Option<Vec<Diagnostic>>,
}

impl BackendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            diagnostics: None,
        }
    }

    pub fn from_diagnostics(diagnostics: Vec<Diagnostic>) -> Self {
        let message = diagnostics
            .iter()
            .map(|diagnostic| format!("{}: {}", diagnostic.code, diagnostic.message))
            .collect::<Vec<_>>()
            .join("\n");
        Self {
            message,
            diagnostics: Some(diagnostics),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendTarget {
    Native,
    Php,
    Debug,
    Wasm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeProfile {
    Fast,
    Release,
}

impl NativeProfile {
    /// Every native profile this doriac build compiles, in a fixed order.
    /// `Release` lowers through LLVM, which exists only with the
    /// `llvm-backend` feature; without it `codegen_native` rejects the
    /// profile with a rebuild hint. Code that runs a program on each native
    /// profile iterates this list instead of re-deriving the feature itself.
    pub const AVAILABLE: &'static [Self] = &[
        Self::Fast,
        #[cfg(feature = "llvm-backend")]
        Self::Release,
    ];

    /// Whether this doriac build compiles `self`; agrees with [`Self::AVAILABLE`].
    pub const fn is_available(self) -> bool {
        match self {
            Self::Fast => true,
            Self::Release => cfg!(feature = "llvm-backend"),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Release => "release",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileOptions {
    pub target: BackendTarget,
    pub native_profile: NativeProfile,
    /// The link inputs of the native libraries the program names
    /// (Decision 0148 section 18).
    pub linking: crate::native_link::NativeLinking,
}

impl CompileOptions {
    pub fn new(target: BackendTarget) -> Self {
        Self {
            target,
            native_profile: NativeProfile::Fast,
            linking: crate::native_link::NativeLinking::default(),
        }
    }

    pub fn native(native_profile: NativeProfile) -> Self {
        Self {
            native_profile,
            ..Self::new(BackendTarget::Native)
        }
    }
}

impl BackendTarget {
    pub fn name(self) -> &'static str {
        match self {
            BackendTarget::Native => "native",
            BackendTarget::Php => "php",
            BackendTarget::Debug => "debug",
            BackendTarget::Wasm => "wasm",
        }
    }

    pub fn is_available(self) -> bool {
        matches!(
            self,
            BackendTarget::Native | BackendTarget::Php | BackendTarget::Debug
        )
    }

    pub fn description(self) -> &'static str {
        match self {
            BackendTarget::Native => "native machine code",
            BackendTarget::Php => "PHP compatibility/inspection",
            BackendTarget::Debug => "debug interpreter",
            BackendTarget::Wasm => "WebAssembly",
        }
    }
}

impl FromStr for BackendTarget {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "native" => Ok(BackendTarget::Native),
            "php" => Ok(BackendTarget::Php),
            "debug" => Ok(BackendTarget::Debug),
            "wasm" => Ok(BackendTarget::Wasm),
            _ => Err(format!("unknown backend target `{value}`")),
        }
    }
}

pub struct PhpBackend;

impl Backend for PhpBackend {
    fn target(&self) -> BackendTarget {
        BackendTarget::Php
    }

    fn emit(&self, program: &hir::Program) -> Result<BackendOutput, BackendError> {
        emit_php(program, &crate::native_link::NativeLinking::default())
    }
}

/// PHP output. A program with unsafe regions runs them in the native
/// companion library, built with `linking` (Decision 0148 section 23).
/// PHP output, written from validated MIR (Decision 0148, amendment of
/// 2026-12-18).
fn emit_php(
    program: &hir::Program,
    linking: &crate::native_link::NativeLinking,
) -> Result<BackendOutput, BackendError> {
    let validated = lower_validated_mir(program)?;
    let runtime = (!program.semantic_info.closures.is_empty()
        || !program.semantic_info.callable_value_calls.is_empty()
        || !program.semantic_info.unsafe_contexts.is_empty())
    .then_some(&validated);
    codegen_php::generate_artifact_from_mir(program, &validated, runtime, linking).map_err(
        |error| match error {
            codegen_php::PhpFromMirError::Backend(error) => error,
            codegen_php::PhpFromMirError::NotYetCovered(construct) => BackendError::new(format!(
                "PHP output from MIR does not write {construct} yet"
            )),
        },
    )
}

/// PHP output whose program text is written from validated MIR (Decision
/// 0148, amendment of 2026-12-18). It runs beside [`emit_php`] until PHP
/// output switches over to it.
pub fn emit_php_from_mir(
    program: &hir::Program,
) -> Result<BackendOutput, codegen_php::PhpFromMirError> {
    let validated = lower_validated_mir(program)?;
    let runtime = (!program.semantic_info.closures.is_empty()
        || !program.semantic_info.callable_value_calls.is_empty()
        || !program.semantic_info.unsafe_contexts.is_empty())
    .then_some(&validated);
    codegen_php::generate_artifact_from_mir(
        program,
        &validated,
        runtime,
        &crate::native_link::NativeLinking::default(),
    )
}

pub struct NativeBackend;

impl Backend for NativeBackend {
    fn target(&self) -> BackendTarget {
        BackendTarget::Native
    }

    fn emit(&self, program: &hir::Program) -> Result<BackendOutput, BackendError> {
        emit_native(
            program,
            NativeProfile::Fast,
            &crate::native_link::NativeLinking::default(),
        )
    }
}

fn emit_native(
    program: &hir::Program,
    native_profile: NativeProfile,
    linking: &crate::native_link::NativeLinking,
) -> Result<BackendOutput, BackendError> {
    let mir = lower_validated_mir(program)?;
    let executable = codegen_native::generate_linked_executable(&mir, native_profile, linking)?;
    Ok(BackendOutput::Executable {
        extension: native_executable_extension().to_string(),
        bytes: executable.bytes,
        runtime_files: executable.runtime_files,
    })
}

pub struct DebugBackend;

impl Backend for DebugBackend {
    fn target(&self) -> BackendTarget {
        BackendTarget::Debug
    }

    fn emit(&self, program: &hir::Program) -> Result<BackendOutput, BackendError> {
        emit_debug(program, &crate::native_link::NativeLinking::default())
    }
}

/// Runs the program in the interpreter. Its unsafe regions run in the
/// native companion library, built with `linking` (Decision 0148 section
/// 23).
fn emit_debug(
    program: &hir::Program,
    linking: &crate::native_link::NativeLinking,
) -> Result<BackendOutput, BackendError> {
    let mir = lower_validated_mir(program)?;
    let io = mir_interpreter::MirIo {
        linking: linking.clone(),
        ..mir_interpreter::MirIo::default()
    };
    let output = mir_interpreter::interpret_with_io(&mir, io)
        .map_err(|error| {
            if error.diagnostics.is_empty() {
                BackendError::from_diagnostics(vec![Diagnostic::new(
                    "M1102",
                    format!("MIR interpreter failure: {error}"),
                    Span::default(),
                )])
            } else {
                BackendError::from_diagnostics(error.diagnostics)
            }
        })?
        .output;

    Ok(BackendOutput::Text {
        extension: "debug".to_string(),
        contents: mir_interpreter::render_debug_output(&output),
    })
}

fn lower_validated_mir(program: &hir::Program) -> Result<mir::Program, BackendError> {
    let mir = mir_lowering::lower_program(program).map_err(BackendError::from_diagnostics)?;
    crate::mir_validation::validate_program(&mir)?;
    Ok(mir)
}

pub fn emit(program: &hir::Program, target: BackendTarget) -> Result<BackendOutput, BackendError> {
    emit_with_options(program, CompileOptions::new(target))
}

pub fn emit_with_options(
    program: &hir::Program,
    options: CompileOptions,
) -> Result<BackendOutput, BackendError> {
    if options.target != BackendTarget::Native && options.native_profile == NativeProfile::Release {
        return Err(BackendError::new(
            "--release is only valid for the native target",
        ));
    }

    match options.target {
        BackendTarget::Native => emit_native(program, options.native_profile, &options.linking),
        BackendTarget::Php => emit_php(program, &options.linking),
        BackendTarget::Debug => emit_debug(program, &options.linking),
        BackendTarget::Wasm => Err(format!(
            "backend `{}` ({}) is planned but not implemented yet",
            options.target.name(),
            options.target.description()
        )
        .into()),
    }
}

impl From<String> for BackendError {
    fn from(message: String) -> Self {
        BackendError::new(message)
    }
}

pub(crate) fn native_executable_extension() -> &'static str {
    if cfg!(windows) {
        "exe"
    } else {
        ""
    }
}
