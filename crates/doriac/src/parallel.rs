//! Independent compiler work on the machine's cores.

#[cfg(feature = "llvm-backend")]
pub(crate) mod ordered;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{Scope, ScopedJoinHandle};

/// Address space for one worker's stack. Checks recurse as deep as the source
/// nests, so a worker must take whatever the main thread can.
const STACK_BYTES: usize = 64 << 20;

/// A thread that is always waited for. Letting go of one that is about to end
/// can crash: glibc's `pthread_detach` reads the thread's record after the
/// thread may have freed it together with a stack of this size.
pub(crate) struct Thread<'scope, T>(Option<ScopedJoinHandle<'scope, T>>);

impl<T> Thread<'_, T> {
    pub(crate) fn join(mut self) -> std::thread::Result<T> {
        self.0.take().expect("a thread is joined once").join()
    }
}

impl<T> Drop for Thread<'_, T> {
    fn drop(&mut self) {
        let Some(Err(panic)) = self.0.take().map(ScopedJoinHandle::join) else {
            return;
        };
        if !std::thread::panicking() {
            std::panic::resume_unwind(panic);
        }
    }
}

/// Work that runs beside the caller, or that the caller already did.
pub(crate) enum Worker<'scope, T> {
    Started(Thread<'scope, T>),
    Finished(T),
}

impl<T> Worker<'_, T> {
    pub(crate) fn join(self) -> std::thread::Result<T> {
        match self {
            Self::Started(handle) => handle.join(),
            Self::Finished(result) => Ok(result),
        }
    }
}

/// Starts a thread for `work`, unless the system refuses one. A process limit
/// must not stop a program from compiling, so the caller then does the work.
pub(crate) fn start<'scope, T: Send + 'scope>(
    scope: &'scope Scope<'scope, '_>,
    work: impl FnOnce() -> T + Send + 'scope,
) -> Option<Thread<'scope, T>> {
    #[cfg(test)]
    if tests::REFUSE_THREADS.get() {
        return None;
    }
    std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn_scoped(scope, work)
        .ok()
        .map(|handle| Thread(Some(handle)))
}

/// Frees `value` on another thread, so that the build does not wait for memory
/// nothing reads any more. A program that exits meanwhile leaves the rest to
/// the system. When the system refuses the thread, the value is freed here
/// before returning. The thread is let go of, so it has to outlast everything
/// (see [`Thread`]): one thread frees all values and never ends.
pub(crate) fn release<T: Send + 'static>(value: T) {
    #[cfg(test)]
    if tests::REFUSE_THREADS.get() {
        return;
    }
    static VALUES: OnceLock<Option<Sender<Box<dyn Send>>>> = OnceLock::new();
    let values = VALUES.get_or_init(|| {
        let (values, released) = channel::<Box<dyn Send>>();
        // Values nest as deep as the source, and freeing them recurses as deep.
        let freeing = std::thread::Builder::new().stack_size(STACK_BYTES);
        let started = freeing.spawn(move || released.into_iter().for_each(drop));
        started.is_ok().then_some(values)
    });
    if let Some(values) = values {
        // A value that cannot be sent comes back and is freed here.
        let _ = values.send(Box::new(value));
    }
}

/// Runs `work` on a thread of its own, or here before returning when the
/// system refuses one.
pub(crate) fn spawn<'scope, T: Send + 'scope>(
    scope: &'scope Scope<'scope, '_>,
    work: impl FnOnce() -> T + Send + 'scope,
) -> Worker<'scope, T> {
    // A refused thread drops what it was given, so the work stays shared.
    let work = Arc::new(Mutex::new(Some(work)));
    let take = |work: &Mutex<Option<_>>| {
        work.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("the work runs once")
    };
    let started = work.clone();
    match start(scope, move || take(&started)()) {
        Some(handle) => Worker::Started(handle),
        None => Worker::Finished(take(&work)()),
    }
}

pub(crate) fn worker_count(tasks: usize) -> usize {
    // Asking the system reads files, which costs more than a small task.
    if tasks <= 1 {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(tasks)
}

/// How many workers to check `bodies` functions with. A body or two takes less
/// time than starting a thread.
pub(crate) fn body_workers(bodies: usize) -> usize {
    worker_count(bodies / 16)
}

/// Runs `check` on every item. Of several failures it reports the first
/// item's, so the outcome does not depend on timing.
pub(crate) fn check_all<T: Sync, E: Send>(
    items: &[T],
    check: impl Fn(usize, &T) -> Result<(), E> + Sync,
) -> Result<(), E> {
    // Threads cost more than a small batch saves.
    const BATCH: usize = 8;
    let workers = worker_count(items.len() / BATCH);
    if workers == 1 {
        return items
            .iter()
            .enumerate()
            .try_for_each(|(index, item)| check(index, item));
    }
    let next = AtomicUsize::new(0);
    let run = || {
        let mut failure = None::<(usize, E)>;
        loop {
            let start = next.fetch_add(BATCH, Ordering::Relaxed);
            if start >= items.len() {
                return failure;
            }
            let end = (start + BATCH).min(items.len());
            for (offset, item) in items[start..end].iter().enumerate() {
                let index = start + offset;
                if let Err(error) = check(index, item) {
                    if failure.as_ref().is_none_or(|(first, _)| index < *first) {
                        failure = Some((index, error));
                    }
                    break;
                }
            }
        }
    };
    let failure = std::thread::scope(|scope| {
        let others = (1..workers)
            .map_while(|_| start(scope, run))
            .collect::<Vec<_>>();
        let own = run();
        others
            .into_iter()
            .map(|worker| worker.join().expect("compiler worker panicked"))
            .chain([own])
            .flatten()
            .min_by_key(|(index, _)| *index)
    });
    match failure {
        Some((_, error)) => Err(error),
        None => Ok(()),
    }
}

/// The result of `work` for each index below `count`, in order.
#[cfg(feature = "llvm-backend")]
pub(crate) fn map_each<T: Send>(count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let mut workers = vec![(); worker_count(count)];
    map_with(&mut workers, count, |(), index| work(index))
}

pub(crate) type Job<'a> = Box<dyn FnOnce() + Send + 'a>;

/// Runs every job once, on as many as `workers` threads. They start in order.
pub(crate) fn run_all(workers: usize, jobs: Vec<Job<'_>>) {
    let count = jobs.len();
    let jobs = Mutex::new(jobs.into_iter());
    let next = || jobs.lock().unwrap_or_else(PoisonError::into_inner).next();
    map_with(
        &mut vec![(); workers.clamp(1, count.max(1))],
        count,
        |(), _| next().expect("every job is still to run")(),
    );
}

/// The result of `work` for each index below `count`, in order. Every state
/// serves one worker, which takes one index after another.
pub(crate) fn map_with<S: Send, T: Send>(
    states: &mut [S],
    count: usize,
    work: impl Fn(&mut S, usize) -> T + Sync,
) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let run = |state: &mut S| {
        std::iter::from_fn(|| {
            let index = next.fetch_add(1, Ordering::Relaxed);
            (index < count).then(|| (index, work(state, index)))
        })
        .collect::<Vec<_>>()
    };
    let (own, others) = states.split_first_mut().expect("the caller is a worker");
    let run = &run;
    let mut results = std::thread::scope(|scope| {
        let others = others
            .iter_mut()
            .map_while(|state| start(scope, move || run(state)))
            .collect::<Vec<_>>();
        let mut results = run(own);
        for worker in others {
            match worker.join() {
                Ok(done) => results.extend(done),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        results
    });
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::symbols::BindingId;

    thread_local! {
        /// Makes the current thread's requests for workers fail.
        pub(super) static REFUSE_THREADS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    pub(crate) fn without_threads<T>(run: impl FnOnce() -> T) -> T {
        REFUSE_THREADS.set(true);
        let result = run();
        REFUSE_THREADS.set(false);
        result
    }

    #[test]
    fn the_caller_does_the_work_of_a_refused_thread() {
        let caller = std::thread::current().id();
        without_threads(|| {
            let worker = std::thread::scope(|scope| {
                spawn(scope, || std::thread::current().id()).join().unwrap()
            });
            assert_eq!(worker, caller);
            let items = (0..5_000).collect::<Vec<usize>>();
            let outcome = check_all(&items, |_, item| {
                assert_eq!(std::thread::current().id(), caller);
                (item % 997 != 996).then_some(()).ok_or(*item)
            });
            assert_eq!(outcome, Err(996));
        });
    }

    #[test]
    fn one_lasting_thread_frees_every_released_value() {
        struct Freed(Sender<std::thread::ThreadId>);
        impl Drop for Freed {
            fn drop(&mut self) {
                self.0.send(std::thread::current().id()).unwrap();
            }
        }
        let (sender, freed) = channel();
        for _ in 0..3 {
            release(Freed(sender.clone()));
        }
        let first = freed.recv().unwrap();
        assert_ne!(first, std::thread::current().id());
        assert_eq!(freed.recv().unwrap(), first);
        assert_eq!(freed.recv().unwrap(), first);
    }

    #[test]
    fn a_worker_nobody_joins_is_waited_for() {
        let done = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            drop(spawn(scope, || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                done.store(1, Ordering::Release);
            }));
            assert_eq!(done.load(Ordering::Acquire), 1);
        });
    }

    #[test]
    fn a_program_compiles_to_the_same_bytes_without_threads() {
        let source = include_str!("../../../examples/native/main_byte_region_reuse.doria");
        let program = crate::lower_source("no-threads.doria", source).unwrap();
        let compile = || {
            let output = crate::backend::emit(&program, crate::backend::BackendTarget::Native);
            let crate::backend::BackendOutput::Executable { bytes, .. } = output.unwrap() else {
                panic!("the native target makes an executable");
            };
            bytes
        };
        assert!(without_threads(compile) == compile());
    }

    /// Enough functions for every worker: chains of calls, two that call each
    /// other, and values that narrow, move and are cleaned up on the way.
    fn many_functions() -> String {
        let mut source = String::from("class Note { function __construct(string $text) {} }\n");
        for index in 0..200 {
            let next = (index + 7) % 211;
            let call = match index {
                _ if index % 10 == 3 => format!("odd{index}($depth - 1)"),
                _ if next < 200 && next > index => format!("make{next}($depth - 1)"),
                _ => "null".to_string(),
            };
            source.push_str(&format!(
                "function make{index}(int $depth): ?Note {{\n\
                 if ($depth <= 0) {{ return new Note(\"n{index}\"); }}\n\
                 ?Note $made = {call};\n\
                 if ($made == null) {{ return new Note(\"m{index}\"); }}\n\
                 return $made;\n}}\n"
            ));
            if index % 10 == 3 {
                source.push_str(&format!(
                    "function odd{index}(int $depth): ?Note {{\n\
                     return $depth <= 0 ? null : make{index}($depth - 1);\n}}\n"
                ));
            }
        }
        source.push_str(
            "function main(): void {\n\
             let $note = make0(9);\n\
             if ($note != null) { echo $note->text; }\n}\n",
        );
        source
    }

    #[test]
    fn functions_check_the_same_on_any_number_of_workers() {
        let lower = |source: &str| crate::lower_source("many-functions.doria", source);
        let accepted = many_functions();
        let emitted = |program: &crate::hir::Program| {
            let output = crate::backend::emit(program, crate::backend::BackendTarget::Native);
            let crate::backend::BackendOutput::Executable { bytes, .. } = output.unwrap() else {
                panic!("the native target makes an executable");
            };
            bytes
        };
        let alone = without_threads(|| lower(&accepted)).unwrap();
        assert!(emitted(&alone) == emitted(&lower(&accepted).unwrap()));

        let refused = accepted.replace("return $made;", "let $kept = $made; return $made;");
        let alone = without_threads(|| lower(&refused)).unwrap_err();
        assert_eq!(alone.len(), 200);
        assert_eq!(alone, lower(&refused).unwrap_err());
    }

    /// Functions share the names they do not find. Each name is reported at its
    /// first use only, whichever worker meets it first.
    #[test]
    fn names_resolve_the_same_on_any_number_of_workers() {
        let mut source = String::from("use Acme\\Shared;\n");
        for index in 0..200 {
            let name = index % 7;
            source.push_str(&format!(
                "function make{index}(Shared $first, Acme\\Part{name} $second): void {{\n\
                 let $made = new Acme\\Part{name}();\n}}\n"
            ));
        }
        let program = crate::parse_source("names.doria", &source).unwrap();
        let context = crate::names::CompilationContext::standalone("names.doria");
        let resolve = || crate::names::resolve_program_for_ide(&program, &context);
        let alone = without_threads(resolve);
        let together = resolve();
        assert_eq!(alone.diagnostics.len(), 1 + 7);
        assert_eq!(alone.diagnostics, together.diagnostics);
        assert!(alone.resolved.facts == together.resolved.facts);
        assert!(alone.resolved.program == together.resolved.program);
        assert!(alone.resolved.facts.unresolved.len() >= 200);
    }

    /// Every function meets types, enum instances and bindings that others also
    /// meet, or that no function before it met.
    #[test]
    fn bodies_find_the_same_facts_on_any_number_of_workers() {
        let mut source = String::from(
            "class Box<T> { function __construct(take T $value) {} }\n\
             enum Packet<T> { case Value(T $value); case Empty; }\n",
        );
        for index in 0..90 {
            let shared = index / 3;
            source.push_str(&format!(
                "class Item{index} {{ function __construct(int $size) {{}} }}\n\
                 function use{index}(int $size): int {{\n\
                 let $box = new Box<Item{shared}>(new Item{shared}($size));\n\
                 Packet<Item{index}> $packet = Packet::Value(new Item{index}($size));\n\
                 let $add = fn(int $more) with ($size) => $size + $more;\n\
                 int $found = match ($packet) {{\n\
                 Packet::Value($item) => $item->size,\n\
                 Packet::Empty => $box->value->size,\n}};\n\
                 return $add($found);\n}}\n"
            ));
        }
        source.push_str("function main(): void { echo use0(1) + use89(2); }\n");
        let analyze = |source: &str| {
            let found = crate::analyze_source_for_ide("bodies.doria", source);
            found.unwrap().1
        };
        let alone = without_threads(|| analyze(&source));
        assert_eq!(alone.diagnostics, []);
        assert!(alone == analyze(&source));

        let instances = alone.info.enums.iter().filter_map(|found| {
            let number = found.name.strip_prefix("Packet<Item")?.strip_suffix('>')?;
            Some(number.parse::<usize>().unwrap())
        });
        assert!(instances.eq(0..90), "numbers follow the source");
        let bindings = &alone.info.binding_resolution.declarations_by_id;
        assert!((0..bindings.len()).all(|id| bindings.contains_key(&BindingId(id))));

        let refused = source.replace("return $add($found);", "return \"\";");
        let alone = without_threads(|| analyze(&refused));
        assert_eq!(alone.diagnostics.len(), 90);
        assert!(alone == analyze(&refused));
    }

    #[test]
    fn reports_the_first_failure_whatever_the_workers_do() {
        let items = (0..5_000).collect::<Vec<usize>>();
        for _ in 0..50 {
            let outcome = check_all(&items, |index, item| {
                assert_eq!(index, *item);
                (item % 997 != 996).then_some(()).ok_or(*item)
            });
            assert_eq!(outcome, Err(996));
        }
        assert_eq!(check_all(&items, |_, _| Ok::<_, ()>(())), Ok(()));
    }

    #[cfg(feature = "llvm-backend")]
    #[test]
    fn maps_every_index_in_order() {
        for count in [0, 1, 2, 100] {
            let expected = (0..count).map(|index| index * 2).collect::<Vec<_>>();
            assert_eq!(map_each(count, |index| index * 2), expected);
            assert_eq!(
                without_threads(|| map_each(count, |index| index * 2)),
                expected
            );
        }
    }

    #[test]
    fn checks_every_item_once() {
        for count in [0, 1, 7, 8, 9, 100, 1_000] {
            let visits = (0..count).map(|_| AtomicUsize::new(0)).collect::<Vec<_>>();
            check_all(&visits, |_, visit| {
                visit.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert!(visits
                .iter()
                .all(|visit| visit.load(Ordering::Relaxed) == 1));
        }
    }

    #[test]
    fn a_worker_recurses_as_deep_as_the_main_thread() {
        fn depth(left: usize) -> usize {
            let frame = std::hint::black_box([left; 64]);
            if left == 0 {
                0
            } else {
                depth(left - 1) + frame[0] / left
            }
        }
        // Ten megabytes of frames, more than a main thread usually has.
        let reached = std::thread::scope(|scope| spawn(scope, || depth(20_000)).join());
        assert_eq!(reached.unwrap(), 20_000);
    }
}
