//! The steps from a storage root to the storage a name denotes.

use super::Projection;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Copies share the steps, and the steps carry their hash. A name in a deeply
/// nested value costs no more to copy, look up or store than a short one.
#[derive(Clone, Default)]
pub(super) struct Path(Option<Rc<Steps>>);

struct Steps {
    hash: u64,
    steps: Vec<Projection>,
}

impl Path {
    pub(super) fn push(&mut self, step: Projection) {
        self.edit(|steps| steps.push(step));
    }

    pub(super) fn truncate(&mut self, length: usize) {
        if length < self.len() {
            self.edit(|steps| steps.truncate(length));
        }
    }

    /// Puts `prefix` in place of the first `replaced` steps.
    pub(super) fn rebase(&mut self, replaced: usize, prefix: &Self) {
        if self.len() == replaced {
            self.clone_from(prefix);
        } else {
            self.edit(|steps| {
                steps.splice(..replaced, prefix.iter().cloned());
            });
        }
    }

    fn edit(&mut self, change: impl FnOnce(&mut Vec<Projection>)) {
        let mut steps = match self.0.take().map(Rc::try_unwrap) {
            None => Vec::new(),
            Some(Ok(owned)) => owned.steps,
            Some(Err(shared)) => shared.steps.clone(),
        };
        change(&mut steps);
        *self = steps.into();
    }
}

impl From<Vec<Projection>> for Path {
    fn from(steps: Vec<Projection>) -> Self {
        if steps.is_empty() {
            return Self(None);
        }
        let mut hasher = crate::collections::FastHasher::default();
        steps.hash(&mut hasher);
        let hash = hasher.finish();
        Self(Some(Rc::new(Steps { hash, steps })))
    }
}

impl std::ops::Deref for Path {
    type Target = [Projection];

    fn deref(&self) -> &[Projection] {
        self.0.as_deref().map_or(&[], |path| &path.steps)
    }
}

impl PartialEq for Path {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                Rc::ptr_eq(left, right) || left.hash == right.hash && left.steps == right.steps
            }
            _ => false,
        }
    }
}

impl Eq for Path {}

impl Hash for Path {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.as_ref().map_or(0, |path| path.hash));
    }
}

impl std::fmt::Debug for Path {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.iter().collect::<Vec<_>>().fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(path: &Path) -> u64 {
        let mut hasher = crate::collections::FastHasher::default();
        path.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn an_edited_path_equals_one_built_with_the_same_steps() {
        use Projection::{Key, MixedPayload};
        let mut path = Path::default();
        assert_eq!(path, Path::from(Vec::new()));
        path.push(Key);
        let shared = path.clone();
        path.push(MixedPayload);
        // Editing one copy leaves the others alone.
        assert_eq!(*shared, [Key]);
        let built = Path::from(vec![Key, MixedPayload]);
        assert_eq!(path, built);
        assert_eq!(hash(&path), hash(&built));
        assert_ne!(path, shared);

        path.rebase(1, &built);
        assert_eq!(*path, [Key, MixedPayload, MixedPayload]);
        path.rebase(3, &shared);
        assert_eq!(path, shared);
        path.truncate(0);
        assert_eq!(path, Path::default());
        assert_eq!(hash(&path), hash(&Path::default()));
    }
}
