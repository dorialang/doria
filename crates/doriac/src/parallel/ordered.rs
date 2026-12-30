//! Work whose parts need the results of others.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};

use super::{map_each, worker_count};

/// The result of `work` for each index of `dependencies`, in order. An index
/// is due once the lower ones it depends on have results, which `work` can
/// read. After a failure no further work starts.
pub(crate) fn map_after<T: Send + Sync, E: Send>(
    dependencies: &[Vec<usize>],
    work: impl Fn(usize, &[OnceLock<T>]) -> Result<T, E> + Sync,
) -> Result<Vec<T>, E> {
    struct Progress<E> {
        due: BinaryHeap<Reverse<usize>>,
        waiting: Vec<usize>,
        left: usize,
        failure: Option<E>,
        stopped: bool,
    }
    /// Lets the other workers leave when this one panics.
    struct Leave<'a, E>(&'a Mutex<Progress<E>>, &'a Condvar);
    impl<E> Drop for Leave<'_, E> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let mut progress = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                progress.stopped = true;
                self.1.notify_all();
            }
        }
    }
    let count = dependencies.len();
    let mut dependents = vec![Vec::new(); count];
    for (index, needs) in dependencies.iter().enumerate() {
        for need in needs {
            assert!(*need < index, "work depends only on what precedes it");
            dependents[*need].push(index);
        }
    }
    let results = (0..count).map(|_| OnceLock::new()).collect::<Vec<_>>();
    let waiting = dependencies.iter().map(Vec::len).collect::<Vec<_>>();
    let progress = Mutex::new(Progress {
        due: (0..count)
            .filter(|index| waiting[*index] == 0)
            .map(Reverse)
            .collect(),
        waiting,
        left: count,
        failure: None,
        stopped: false,
    });
    let changed = Condvar::new();
    map_each(worker_count(count), |_| {
        let _leave = Leave(&progress, &changed);
        let mut state = progress.lock().unwrap_or_else(PoisonError::into_inner);
        while state.left > 0 && !state.stopped {
            let Some(Reverse(index)) = state.due.pop() else {
                state = (changed.wait(state)).unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            drop(state);
            let result = work(index, &results);
            state = progress.lock().unwrap_or_else(PoisonError::into_inner);
            match result {
                Ok(result) => {
                    let first = results[index].set(result).is_ok();
                    assert!(first, "each index is due once");
                    state.left -= 1;
                    for dependent in &dependents[index] {
                        state.waiting[*dependent] -= 1;
                        if state.waiting[*dependent] == 0 {
                            state.due.push(Reverse(*dependent));
                        }
                    }
                }
                Err(error) => {
                    state.failure.get_or_insert(error);
                    state.stopped = true;
                }
            }
            changed.notify_all();
        }
    });
    let progress = progress.into_inner();
    match progress.unwrap_or_else(PoisonError::into_inner).failure {
        Some(error) => Err(error),
        None => Ok((results.into_iter())
            .map(|result| result.into_inner().expect("all work is done"))
            .collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parallel::tests::without_threads;

    #[test]
    fn work_starts_once_what_it_depends_on_is_done() {
        let dependencies = (0..200_usize)
            .map(|index| {
                (1..4)
                    .filter_map(|back| index.checked_sub(back * 7))
                    .collect()
            })
            .collect::<Vec<Vec<usize>>>();
        let sum = |index: usize, results: &[OnceLock<usize>]| {
            let earlier = dependencies[index].iter();
            Ok::<_, ()>(
                index
                    + earlier
                        .map(|need| results[*need].get().unwrap())
                        .sum::<usize>(),
            )
        };
        let together = map_after(&dependencies, sum).unwrap();
        assert_eq!(
            together,
            without_threads(|| map_after(&dependencies, sum)).unwrap()
        );
        assert_eq!(
            together[7..14].iter().sum::<usize>(),
            (0..14).sum::<usize>()
        );
        let failed = map_after(&dependencies, |index, _| match index {
            50 => Err(index),
            _ => Ok(()),
        });
        assert_eq!(failed, Err(50));
    }
}
