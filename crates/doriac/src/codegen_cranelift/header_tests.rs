//! Saved code stays valid when another function's body changes, because the
//! key of a function holds the header of every function it names. So no code
//! may depend on more of another function than its header. Every program that
//! a unit test lowers is checked for that.

use super::parallel::{Added, FunctionModule};
use super::{lower_body, DeclaredNativeItems, NativeBody};
use crate::mir;
use crate::mir_validation::OptimizationFacts;
use cranelift_module::FuncId;
use cranelift_object::ObjectModule;

/// `function` without what `saved_results::key` leaves out of its header.
fn header(function: &mir::Function) -> mir::Function {
    let named = (function.params.iter()).map(|parameter| parameter.0 + 1);
    let named = named.max().unwrap_or(0);
    let mut header = function.clone();
    header.source_span = Default::default();
    header.locals.truncate(named);
    header.blocks.clear();
    header.unsafe_regions.clear();
    header.structure = Default::default();
    header
}

fn describe(id: FuncId, context: &cranelift_codegen::Context, added: &Added) -> String {
    format!("{id} {} {added:?}", context.func.display())
}

pub(super) fn assert_lowers_from_headers(
    module: &ObjectModule,
    program: &mir::Program,
    declarations: &DeclaredNativeItems<'_>,
    optimization: &OptimizationFacts,
    bodies: &[NativeBody<'_>],
) {
    let isa = cranelift_module::Module::isa(module);
    let mut headers = program.clone();
    headers.sources.clear();
    headers.readable = Default::default();
    headers.escape = Default::default();
    headers.functions = program.functions.iter().map(header).collect();
    let lower = |program: &mir::Program, body: &NativeBody<'_>| {
        let functions = FunctionModule::new(isa, module);
        let (id, context) = lower_body(&functions, program, declarations, optimization, body)?;
        Ok::<_, super::BackendError>(describe(id, &context, &functions.into_added()))
    };
    for body in bodies {
        let own = match body {
            NativeBody::Function(function) => Some(function.id.0),
            _ => None,
        };
        // A program that does not lower is reported where it is compiled.
        let Ok(expected) = lower(program, body) else {
            continue;
        };
        if let Some(own) = own {
            headers.functions[own] = program.functions[own].clone();
        }
        let actual = lower(&headers, body).unwrap_or_else(|error| format!("{error:?}"));
        assert_eq!(
            actual, expected,
            "code depends on more of another function than its header"
        );
        if let Some(own) = own {
            headers.functions[own] = header(&program.functions[own]);
        }
    }
}

#[test]
fn the_examples_lower_from_headers() {
    let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/native");
    let programs = (std::fs::read_dir(examples).unwrap())
        .map(|file| file.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "doria")
        })
        .filter_map(|path| {
            let source = std::fs::read_to_string(&path).unwrap();
            crate::lower_source_to_mir(path.display().to_string(), source).ok()
        })
        .collect::<Vec<_>>();
    assert!(programs.len() > 100, "{} examples", programs.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(program) =
                    programs.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    super::lower_mir_to_object(program).unwrap();
                }
            });
        }
    });
}
