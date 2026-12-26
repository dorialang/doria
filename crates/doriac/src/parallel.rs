//! Independent compiler work on the machine's cores.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{Scope, ScopedJoinHandle};

/// Address space for one worker's stack. Checks recurse as deep as the source
/// nests, so a worker must take whatever the main thread can.
const STACK_BYTES: usize = 64 << 20;

/// Work that runs beside the caller, or that the caller already did.
pub(crate) enum Worker<'scope, T> {
    Started(ScopedJoinHandle<'scope, T>),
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
) -> Option<ScopedJoinHandle<'scope, T>> {
    #[cfg(test)]
    if tests::REFUSE_THREADS.get() {
        return None;
    }
    std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn_scoped(scope, work)
        .ok()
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
    map_with(vec![(); worker_count(count)], count, |(), index| {
        work(index)
    })
}

/// The result of `work` for each index below `count`, in order. Every state
/// serves one worker, which takes one index after another.
pub(crate) fn map_with<S: Send, T: Send>(
    mut states: Vec<S>,
    count: usize,
    work: impl Fn(&mut S, usize) -> T + Sync,
) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let run = |mut state: S| {
        std::iter::from_fn(|| {
            let index = next.fetch_add(1, Ordering::Relaxed);
            (index < count).then(|| (index, work(&mut state, index)))
        })
        .collect::<Vec<_>>()
    };
    let own = states.pop().expect("the caller is a worker");
    let run = &run;
    let mut results = std::thread::scope(|scope| {
        let others = states
            .into_iter()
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
mod tests {
    use super::*;

    thread_local! {
        /// Makes the current thread's requests for workers fail.
        pub(super) static REFUSE_THREADS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    fn without_threads<T>(run: impl FnOnce() -> T) -> T {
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
