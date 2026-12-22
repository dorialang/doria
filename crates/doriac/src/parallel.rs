//! Independent compiler work on the machine's cores.

use std::sync::atomic::{AtomicUsize, Ordering};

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
        let others = (1..workers).map(|_| spawn(scope, run)).collect::<Vec<_>>();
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
