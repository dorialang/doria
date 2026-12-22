//! Independent compiler work on the machine's cores.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Address space for one worker's stack. Checks recurse as deep as the source
/// nests, so a worker must take whatever the main thread can.
const STACK_BYTES: usize = 64 << 20;

pub(crate) fn spawn<'scope, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    work: impl FnOnce() -> T + Send + 'scope,
) -> std::thread::ScopedJoinHandle<'scope, T> {
    std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn_scoped(scope, work)
        .expect("starting a compiler worker")
}

pub(crate) fn worker_count(tasks: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(tasks)
        .max(1)
}

/// Runs `work` on every item, taking `batch` neighbors at a time.
fn run_batches<T: Sync>(items: &[T], batch: usize, work: impl Fn(usize, &T) + Sync) {
    let next = AtomicUsize::new(0);
    let run = || loop {
        let start = next.fetch_add(batch, Ordering::Relaxed);
        let Some(rest) = items.get(start..).filter(|rest| !rest.is_empty()) else {
            return;
        };
        for (offset, item) in rest.iter().take(batch).enumerate() {
            work(start + offset, item);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..worker_count(items.len() / batch) {
            spawn(scope, run);
        }
        run();
    });
}

/// Runs `work` on every item. Each item is worth a thread of its own.
#[cfg(feature = "llvm-backend")]
pub(crate) fn for_each<T: Sync>(items: &[T], work: impl Fn(usize, &T) + Sync) {
    run_batches(items, 1, work);
}

/// Runs `check` on every item. Of several failures it reports the first
/// item's, so the outcome does not depend on timing.
pub(crate) fn check_all<T: Sync, E: Send>(
    items: &[T],
    check: impl Fn(usize, &T) -> Result<(), E> + Sync,
) -> Result<(), E> {
    // Threads cost more than a small batch saves.
    const BATCH: usize = 8;
    let failed = AtomicUsize::new(usize::MAX);
    let failure = Mutex::new(None::<(usize, E)>);
    run_batches(items, BATCH, |index, item| {
        // Only an earlier item can still change the outcome.
        if index > failed.load(Ordering::Relaxed) {
            return;
        }
        if let Err(error) = check(index, item) {
            let mut first = failure.lock().expect("no check panicked");
            if first.as_ref().is_none_or(|(known, _)| index < *known) {
                *first = Some((index, error));
                failed.store(index, Ordering::Relaxed);
            }
        }
    });
    match failure.into_inner().expect("no check panicked") {
        Some((_, error)) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
