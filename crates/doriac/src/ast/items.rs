//! The declarations of a program, shared between the trees that hold them.
//!
//! Each compiler stage hands on its own tree. Most declarations are the same
//! in all of them, so copying a tree copies references, and a declaration is
//! copied only when one of the trees that share it changes it.

use super::Item;
use std::fmt;
use std::ops::{Index, IndexMut};
use std::sync::Arc;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Items(Vec<Arc<Item>>);

impl Items {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn first(&self) -> Option<&Item> {
        self.0.first().map(Arc::as_ref)
    }

    pub fn iter(&self) -> Iter<'_> {
        self.0.iter().map(Arc::as_ref)
    }

    /// Every declaration, to be changed. A shared one is copied even when the
    /// visit leaves it as it is; use [`Items::update`] where most stay.
    pub fn iter_mut(&mut self) -> IterMut<'_> {
        self.0.iter_mut().map(Arc::make_mut)
    }

    pub fn push(&mut self, item: Item) {
        self.0.push(Arc::new(item));
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Item) -> bool) {
        self.0.retain(|item| keep(item));
    }

    /// Adds the declarations of `other`, shared with it.
    pub fn share(&mut self, other: &Items) {
        self.0.extend(other.0.iter().cloned());
    }

    /// Replaces the declarations for which `change` gives a new one.
    pub fn update(&mut self, mut change: impl FnMut(&Item) -> Option<Item>) {
        for item in &mut self.0 {
            if let Some(changed) = change(item) {
                *item = Arc::new(changed);
            }
        }
    }
}

type Iter<'a> = std::iter::Map<std::slice::Iter<'a, Arc<Item>>, fn(&'a Arc<Item>) -> &'a Item>;
type IterMut<'a> =
    std::iter::Map<std::slice::IterMut<'a, Arc<Item>>, fn(&'a mut Arc<Item>) -> &'a mut Item>;
type IntoIter = std::iter::Map<std::vec::IntoIter<Arc<Item>>, fn(Arc<Item>) -> Item>;

impl fmt::Debug for Items {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self).finish()
    }
}

impl Index<usize> for Items {
    type Output = Item;

    fn index(&self, index: usize) -> &Item {
        &self.0[index]
    }
}

impl IndexMut<usize> for Items {
    fn index_mut(&mut self, index: usize) -> &mut Item {
        Arc::make_mut(&mut self.0[index])
    }
}

impl From<Vec<Item>> for Items {
    fn from(items: Vec<Item>) -> Self {
        items.into_iter().collect()
    }
}

impl FromIterator<Item> for Items {
    fn from_iter<T: IntoIterator<Item = Item>>(items: T) -> Self {
        Self(items.into_iter().map(Arc::new).collect())
    }
}

impl Extend<Item> for Items {
    fn extend<T: IntoIterator<Item = Item>>(&mut self, items: T) {
        self.0.extend(items.into_iter().map(Arc::new));
    }
}

impl<'a> IntoIterator for &'a Items {
    type Item = &'a Item;
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut Items {
    type Item = &'a mut Item;
    type IntoIter = IterMut<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl IntoIterator for Items {
    type Item = Item;
    type IntoIter = IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter().map(Arc::unwrap_or_clone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(source: &str) -> Items {
        crate::parse_source("items.doria", source).unwrap().items
    }

    fn shared(left: &Items, right: &Items) -> Vec<bool> {
        left.0
            .iter()
            .zip(&right.0)
            .map(|(left, right)| Arc::ptr_eq(left, right))
            .collect()
    }

    fn rename(item: &mut Item, name: &str) {
        let Item::Class(class) = item else {
            panic!("a class")
        };
        class.name = name.to_string();
    }

    #[test]
    fn a_copy_shares_its_declarations_until_one_is_changed() {
        let original = items("class One {} class Two {} class Three {}");
        let mut copy = original.clone();
        assert_eq!(shared(&original, &copy), [true, true, true]);

        rename(&mut copy[1], "Other");
        assert_eq!(shared(&original, &copy), [true, false, true]);
        assert_eq!(original, items("class One {} class Two {} class Three {}"));
        assert_ne!(original, copy);
    }

    #[test]
    fn an_update_copies_only_what_it_changes() {
        let original = items("class One {} class Two {}");
        let mut copy = original.clone();
        copy.update(|item| {
            let Item::Class(class) = item else {
                return None;
            };
            (class.name == "Two").then(|| {
                let mut item = item.clone();
                rename(&mut item, "Other");
                item
            })
        });
        assert_eq!(shared(&original, &copy), [true, false]);
        assert!(matches!(&copy[1], Item::Class(class) if class.name == "Other"));
        assert!(matches!(&original[1], Item::Class(class) if class.name == "Two"));
    }

    #[test]
    fn declarations_added_from_another_program_are_shared_with_it() {
        let other = items("class Two {} class Three {}");
        let mut all = items("class One {}");
        all.share(&other);
        assert_eq!(all.len(), 3);
        assert_eq!(all, items_moved(&all));
        assert!(Arc::ptr_eq(&all.0[1], &other.0[0]));
        assert!(Arc::ptr_eq(&all.0[2], &other.0[1]));
    }

    fn items_moved(items: &Items) -> Items {
        items.clone().into_iter().collect()
    }
}
