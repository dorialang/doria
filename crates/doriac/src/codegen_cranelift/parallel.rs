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

use super::{backend_failure, verify};
use crate::backend::BackendError;

/// The functions a worker takes at once. Taking one at a time makes the
/// workers wait for each other at the queue.
const BATCH: usize = 8;
/// The batches each worker may have waiting. It bounds the IR held in memory
/// when lowering is faster than compilation.
const QUEUED_PER_WORKER: usize = 2;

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

pub(super) struct FunctionCompiler<'isa> {
    jobs: SyncSender<Vec<Job>>,
    batch: Vec<Job>,
    submitted: usize,
    /// Set when no worker could start: each function compiles as it arrives.
    without_workers: Option<(&'isa dyn TargetIsa, Compiled)>,
}

impl FunctionCompiler<'_> {
    pub(super) fn submit(&mut self, id: FuncId, context: Context) -> Result<(), BackendError> {
        let index = self.submitted;
        self.submitted += 1;
        if let Some((isa, compiled)) = &mut self.without_workers {
            compiled.push((index, compile(id, context, *isa)));
            return Ok(());
        }
        self.batch.push(Job { index, id, context });
        if self.batch.len() == BATCH {
            self.send()?;
        }
        Ok(())
    }

    fn send(&mut self) -> Result<(), BackendError> {
        self.jobs
            .send(std::mem::take(&mut self.batch))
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
            .map_while(|_| crate::parallel::start(scope, || compile_jobs(&queue, isa)))
            .collect::<Vec<_>>();
        let mut compiler = FunctionCompiler {
            jobs,
            batch: Vec::new(),
            submitted: 0,
            without_workers: handles.is_empty().then(|| (isa, Vec::new())),
        };
        let lowered = lower(module, &mut compiler).and_then(|()| compiler.send());
        let FunctionCompiler {
            jobs,
            without_workers,
            ..
        } = compiler;
        drop(jobs);
        let mut compiled = without_workers.map_or_else(Vec::new, |(_, compiled)| compiled);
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

fn compile_jobs(queue: &Mutex<Receiver<Vec<Job>>>, isa: &dyn TargetIsa) -> Compiled {
    let mut compiled = Vec::new();
    loop {
        let batch = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv();
        let Ok(batch) = batch else {
            return compiled;
        };
        for job in batch {
            compiled.push((job.index, compile(job.id, job.context, isa)));
        }
    }
}

fn compile(
    id: FuncId,
    mut context: Context,
    isa: &dyn TargetIsa,
) -> Result<CompiledFunction, BackendError> {
    verify(&context, isa)?;
    context
        .compile(isa, &mut Default::default())
        .map_err(|error| backend_failure(format!("{:?}", error.inner)))?;
    let code = context
        .compiled_code()
        .ok_or_else(|| backend_failure("Cranelift returned no code"))?;
    Ok(CompiledFunction {
        id,
        alignment: u64::from(code.buffer.alignment),
        bytes: code.buffer.data().to_vec(),
        relocations: code
            .buffer
            .relocs()
            .iter()
            .map(|relocation| ModuleReloc::from_mach_reloc(relocation, &context.func, id))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::{types, AbiParam, InstBuilder};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

    /// A function that takes an `i64` and says it returns `returned`.
    fn identity(returned: types::Type) -> Context {
        let mut context = Context::new();
        let signature = &mut context.func.signature;
        signature.params.push(AbiParam::new(types::I64));
        signature.returns.push(AbiParam::new(returned));
        let mut builder_context = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_all_blocks();
        let value = builder.block_params(entry)[0];
        builder.ins().return_(&[value]);
        context
    }

    #[test]
    fn a_malformed_function_is_refused_before_it_is_compiled() {
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(super::super::native_flags().unwrap())
            .unwrap();
        let compile = |returned| compile(FuncId::from_u32(0), identity(returned), &*isa);

        assert!(!compile(types::I64).unwrap().bytes.is_empty());
        let refused = compile(types::F64).err().expect("the types disagree");
        assert!(format!("{refused:?}").contains("Cranelift verification failed"));
    }
}
