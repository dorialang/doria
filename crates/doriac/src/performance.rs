//! Opt-in compiler performance evidence.
//!
//! The ordinary compile path does not construct, serialize, or write a report.
//! This module deliberately owns a separate path so measurement cannot become a
//! hidden cost paid by every compilation.

use std::fs;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::{BackendError, BackendOutput, CompileOptions};
use crate::diagnostics::Diagnostic;
use crate::names::CompilationContext;
use crate::saved_results::SavedResultsFolders;
use crate::source::SourceFile;
use crate::{codegen_native, lowering, mir_lowering};

pub const REPORT_SCHEMA_VERSION: u64 = 1;

#[derive(Debug)]
pub struct PerformanceCompilation {
    pub output: BackendOutput,
    pub report: Value,
    /// Warnings from checking the program, reported beside the output.
    pub warnings: Vec<Diagnostic>,
}

struct FrontendMeasurement {
    source: Value,
    ast_items: usize,
    phases: Value,
    load: Duration,
    started: Instant,
}

pub fn compile_native_graph(
    graph: &crate::compilation_graph::CompilationGraph,
    plan_path: &str,
    graph_load: Duration,
    command: Vec<String>,
    saved_results: Option<SavedResultsFolders>,
) -> Result<PerformanceCompilation, Vec<Diagnostic>> {
    let started = Instant::now();
    let options = CompileOptions {
        saved_results,
        ..crate::compilation_graph_options(graph)?
    };
    if options.target != crate::backend::BackendTarget::Native {
        return Err(backend_diagnostics(BackendError::new(
            "performance reports require a native target",
        )));
    }
    let hir = crate::lower_compilation_graph(graph)?;
    let frontend = started.elapsed();
    let files = graph
        .sources
        .values()
        .map(|file| {
            json!({
                "identity": file.identity.0,
                "path": file.display_path,
                "bytes": file.source.text.len(),
                "lines": file.source.text.lines().count(),
                "fingerprint": file.content_fingerprint
            })
        })
        .collect::<Vec<_>>();
    emit_native(
        hir,
        options,
        command,
        FrontendMeasurement {
            source: json!({
                "path": plan_path,
                "bytes": graph.sources.values().map(|file| file.source.text.len()).sum::<usize>(),
                "lines": graph.sources.values().map(|file| file.source.text.lines().count()).sum::<usize>(),
                "graphFingerprint": graph.fingerprint,
                "files": files
            }),
            ast_items: graph
                .sources
                .values()
                .map(|file| file.authored.items.len())
                .sum(),
            phases: json!({
                "sourceLoad": unavailable("integrated into graphLoad"),
                "parse": unavailable("integrated into graphLoad"),
                "semanticAnalysis": unavailable("integrated into graphFrontend"),
                "hirLowering": unavailable("integrated into graphFrontend"),
                "graphLoad": available(graph_load),
                "graphFrontend": available(frontend)
            }),
            load: graph_load,
            started,
        },
    )
}

pub fn compile_native(
    path: String,
    text: String,
    options: CompileOptions,
    source_load: Duration,
    command: Vec<String>,
) -> Result<PerformanceCompilation, Vec<Diagnostic>> {
    debug_assert_eq!(options.target, crate::backend::BackendTarget::Native);
    let total_started = Instant::now();
    let source = SourceFile::new(path.clone(), text.clone());

    let started = Instant::now();
    let ast = crate::parse_source_file(&source)?;
    let parse = started.elapsed();
    let ast_item_count = ast.items.len();

    let started = Instant::now();
    let context = CompilationContext::standalone(source.path.clone());
    let prepared = crate::prepare_parsed_source(&source, context.clone(), ast)?;
    let semantic_info = crate::analyze_prepared_source(&prepared, &source)?;
    let semantic = started.elapsed();

    let started = Instant::now();
    let hir = lowering::lower_program_with_semantics(&prepared.resolved, semantic_info)?;
    let hir = crate::complete_standalone_hir(hir, source.clone(), &context);
    let hir_lowering = started.elapsed();
    emit_native(
        hir,
        options,
        command,
        FrontendMeasurement {
            source: json!({"path": path, "bytes": text.len(), "lines": text.lines().count()}),
            ast_items: ast_item_count,
            phases: json!({
                "sourceLoad": available(source_load),
                "parse": available(parse),
                "semanticAnalysis": available(semantic),
                "hirLowering": available(hir_lowering)
            }),
            load: source_load,
            started: total_started,
        },
    )
}

fn emit_native(
    hir: crate::hir::Program,
    options: CompileOptions,
    command: Vec<String>,
    frontend: FrontendMeasurement,
) -> Result<PerformanceCompilation, Vec<Diagnostic>> {
    let started = Instant::now();
    let warnings = hir.semantic_info.warnings.clone();
    let (mir, structure) = mir_lowering::lower_program_with_metrics(&hir)?;
    let mir_lowering = started.elapsed();

    let (executable, native) = codegen_native::generate_executable_with_performance(
        &mir,
        options.native_profile,
        &options.linking,
        options.saved_results.as_ref(),
    )
    .map_err(backend_diagnostics)?;
    let crate::codegen_native::LinkedExecutable {
        bytes,
        runtime_files,
    } = executable;
    let total = frontend.load + frontend.started.elapsed();
    let output_size = bytes.len();
    let runtime_artifact_bytes = fs::metadata(&native.runtime_artifact)
        .ok()
        .map(|metadata| metadata.len());
    // Hashing happens here rather than during selection so ordinary
    // compilation pays nothing for it; a report was explicitly asked for.
    let runtime = native.runtime.provenance();
    let backend = match options.native_profile {
        crate::backend::NativeProfile::Fast => "cranelift",
        crate::backend::NativeProfile::Release => "llvm",
    };
    let mut metrics = json!({
        "sourceLineCount": frontend.source["lines"],
        "astItemCount": frontend.ast_items,
        "outputBytes": output_size,
        "functionCount": mir.functions.len(),
        "classCount": mir.classes.len(),
        "enumCount": structure.enum_count,
        "unitEnumCount": structure.unit_enum_count,
        "backedEnumCount": structure.backed_enum_count,
        "payloadEnumCount": structure.payload_enum_count,
        "copyPayloadEnumCount": structure.copy_payload_enum_count,
        "movePayloadEnumCount": structure.move_payload_enum_count,
        "enumCaseCount": structure.enum_case_count,
        "enumPayloadFieldCount": structure.enum_payload_field_count,
        "maximumPayloadEnumSize": structure.maximum_payload_enum_size,
        "maximumPayloadEnumAlignment": structure.maximum_payload_enum_alignment,
        // Backends may inline this type-aware glue instead of emitting a
        // standalone symbol. These counts describe enum types requiring each
        // operation, not a promise about helper-function shape.
        "enumCopyGlueTypeCount": structure.enum_copy_glue_type_count,
        "enumDropGlueTypeCount": structure.enum_drop_glue_type_count,
        "enumEqualityGlueTypeCount": structure.enum_equality_glue_type_count,
        "collectionTypeCount": mir.collection_types.len(),
        "mirFunctionCount": mir.functions.len(),
        "mirBasicBlockCount": structure.basic_block_count,
        "mirStatementCount": structure.statement_count,
        "mirTerminatorCount": structure.terminator_count,
        "callableSpecializationCount": structure.callable_specialization_count,
        "classSpecializationCount": structure.class_specialization_count,
        "totalGenericSpecializationCount": structure.callable_specialization_count + structure.class_specialization_count,
        "matchExpressionCount": structure.match_expression_count,
        "matchArmCount": structure.match_arm_count,
        "enumMatchCount": structure.enum_match_count,
        "conditionMatchCount": structure.condition_match_count,
        "typePatternCount": structure.type_pattern_count,
        "ternaryCount": structure.ternary_count,
        "whenExpressionCount": structure.when_expression_count,
        "elseWhenBranchCount": structure.else_when_branch_count,
        "givenPreludeCount": structure.given_prelude_count,
        "givenPredicateCount": structure.given_predicate_count,
        "doWhileCount": structure.do_while_count,
        "runtimeArtifactBytes": runtime_artifact_bytes,
        "peakRssBytes": {"available": false, "reason": "portable in-process peak RSS collection is unavailable"}
    });
    let finalizer_facts = [
        ("finalizerCount", structure.finalizer_count),
        ("structuredExitCount", structure.structured_exit_count),
        ("finalizedReturnCount", structure.finalized_return_count),
        ("finalizedBreakCount", structure.finalized_break_count),
        ("finalizedContinueCount", structure.finalized_continue_count),
        (
            "maximumFinalizerNestingDepth",
            structure.maximum_finalizer_nesting_depth,
        ),
    ];
    let metrics_object = metrics
        .as_object_mut()
        .expect("performance metrics are emitted as an object");
    metrics_object.insert("objectBytes".into(), json!(native.object_bytes));
    metrics_object.insert("nativeCodeBytes".into(), json!(native.native_code_bytes));
    for (name, value) in finalizer_facts {
        metrics_object.insert(name.to_string(), json!(value));
    }
    if let serde_json::Value::Object(optimization) = json!(native.optimization) {
        metrics_object.extend(optimization);
    }
    let mut report = json!({
        "schemaVersion": REPORT_SCHEMA_VERSION,
        "compiler": {
            "component": "doriac",
            "toolchainVersion": crate::TOOLCHAIN_VERSION,
            "commit": crate::BUILD_COMMIT
        },
        "command": command,
        "source": frontend.source,
        "target": options.target.name(),
        "profile": options.native_profile.name(),
        "backend": backend,
        "linker": {
            "executable": native.linker,
            "command": native.link_command
        },
        "success": true,
        "totalDurationNs": duration_ns(total),
        "artifacts": {
            "output": {"bytes": output_size},
            // Identity of the archive actually linked. A timing result that
            // cannot name its runtime describes an unknown program, which is
            // how a published finding once had to be withdrawn.
            "runtime": {
                "path": runtime.path,
                "origin": runtime.origin,
                "metadataPath": runtime.metadata_path,
                "bytes": runtime.bytes,
                "sha256": runtime.sha256,
                "abiVersion": runtime.abi_version,
                "runtimeRevision": runtime.runtime_revision,
                "targetTriple": runtime.target_triple,
                "profile": runtime.profile,
                "digestMatchesMetadata": runtime.digest_matches_metadata,
                "identified": runtime.abi_version.is_some()
            }
        },
        "phases": {
            "lexing": unavailable("integrated into parse"),
            "constantEvaluation": unavailable("integrated into semanticAnalysis"),
            "ownershipChecking": unavailable("integrated into semanticAnalysis"),
            "borrowChecking": unavailable("integrated into semanticAnalysis"),
            "mirLowering": available(mir_lowering),
            "mirValidation": available(native.mir_validation),
            "craneliftCodeGeneration": if backend == "cranelift" { available(native.code_generation) } else { unavailable("LLVM profile selected") },
            "llvmCodeGeneration": if backend == "llvm" { available(native.code_generation) } else { unavailable("Cranelift profile selected") },
            "runtimeArtifactSelection": available(native.runtime_selection),
            "objectEmission": unavailable("integrated into the selected code-generation phase"),
            "link": available(native.linking)
        },
        "metrics": metrics
    });
    report["phases"]
        .as_object_mut()
        .expect("phase object")
        .extend(
            frontend
                .phases
                .as_object()
                .expect("frontend phase object")
                .clone(),
        );
    Ok(PerformanceCompilation {
        output: BackendOutput::Executable {
            extension: crate::backend::native_executable_extension().to_string(),
            bytes,
            runtime_files,
        },
        report,
        warnings,
    })
}

fn backend_diagnostics(error: BackendError) -> Vec<Diagnostic> {
    error.diagnostics.unwrap_or_else(|| {
        vec![Diagnostic::new(
            "B0001",
            error.message,
            crate::source::Span::default(),
        )]
    })
}

fn duration_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn available(duration: Duration) -> Value {
    json!({"available": true, "durationNs": duration_ns(duration)})
}

fn unavailable(reason: &str) -> Value {
    json!({"available": false, "reason": reason})
}
