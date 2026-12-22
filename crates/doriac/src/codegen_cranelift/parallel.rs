//! Compiles lowered functions on every available core.
//!
//! Lowering a function to Cranelift IR reads and extends the shared module, so
//! it stays on one thread. Turning that IR into machine code depends only on
//! the function and the target, so workers do it as functions arrive. The
//! module receives the results in submission order, which makes the object
//! independent of scheduling.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Mutex;

use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::Context;
use cranelift_module::{FuncId, Module, ModuleReloc};
use cranelift_object::ObjectModule;

use super::backend_failure;
use crate::backend::BackendError;

/// Lowered functions each worker may have waiting. It bounds the IR held in
/// memory when lowering is faster than compilation.
const QUEUED_PER_WORKER: usize = 8;

struct Job {
    index: usize,
    id: FuncId,
    context: Context,
}

struct CompiledFunction {
    id: FuncId,
    alignment: u64,
    bytes: Vec<u8>,
    relocations: Vec<ModuleReloc>,
}

pub(super) struct FunctionCompiler {
    jobs: SyncSender<Job>,
    submitted: usize,
}

impl FunctionCompiler {
    pub(super) fn submit(&mut self, id: FuncId, context: Context) -> Result<(), BackendError> {
        let index = self.submitted;
        self.submitted += 1;
        self.jobs
            .send(Job { index, id, context })
            .map_err(|_| backend_failure("the function compiler stopped"))
    }
}

/// Runs `lower`, compiles each function it submits, and defines them in
/// `module` in the order they were submitted.
pub(super) fn compile_functions(
    module: &mut ObjectModule,
    isa: &dyn TargetIsa,
    lower: impl FnOnce(&mut ObjectModule, &mut FunctionCompiler) -> Result<(), BackendError>,
) -> Result<(), BackendError> {
    let workers = crate::parallel::worker_count(usize::MAX);
    let (jobs, queue) = mpsc::sync_channel(workers * QUEUED_PER_WORKER);
    let queue = Mutex::new(queue);
    let mut compiled = std::thread::scope(|scope| {
        let handles = (0..workers)
            .map(|_| crate::parallel::spawn(scope, || compile_jobs(&queue, isa)))
            .collect::<Vec<_>>();
        let mut compiler = FunctionCompiler { jobs, submitted: 0 };
        let lowered = lower(module, &mut compiler);
        drop(compiler);
        let mut compiled = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(results) => compiled.extend(results),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        lowered.map(|()| compiled)
    })?;
    compiled.sort_by_key(|(index, _)| *index);
    for (_, function) in compiled {
        let function = function?;
        module
            .define_function_bytes(
                function.id,
                function.alignment,
                &function.bytes,
                &function.relocations,
            )
            .map_err(|error| backend_failure(format!("{error:?}")))?;
    }
    Ok(())
}

type Compiled = Vec<(usize, Result<CompiledFunction, BackendError>)>;

fn compile_jobs(queue: &Mutex<Receiver<Job>>, isa: &dyn TargetIsa) -> Compiled {
    let mut compiled = Vec::new();
    loop {
        let job = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv();
        let Ok(mut job) = job else {
            return compiled;
        };
        let result = compile(&mut job, isa);
        compiled.push((job.index, result));
    }
}

fn compile(job: &mut Job, isa: &dyn TargetIsa) -> Result<CompiledFunction, BackendError> {
    let context = &mut job.context;
    context
        .compile(isa, &mut Default::default())
        .map_err(|error| backend_failure(format!("{:?}", error.inner)))?;
    let code = context
        .compiled_code()
        .ok_or_else(|| backend_failure("Cranelift returned no code"))?;
    Ok(CompiledFunction {
        id: job.id,
        alignment: u64::from(code.buffer.alignment),
        bytes: code.buffer.data().to_vec(),
        relocations: code
            .buffer
            .relocs()
            .iter()
            .map(|relocation| ModuleReloc::from_mach_reloc(relocation, &context.func, job.id))
            .collect(),
    })
}
