//! The checked classes of a program, in class-id order, with the indexes
//! later phases look them up by.

use std::ops::Deref;
use std::sync::Arc;

use super::ClassSemanticInfo;
use crate::class_layout::ClassId;
use crate::collections::HashMap;
use crate::types::{ClassType, ResolvedType};

/// Every class instance the program uses. A class stands at the position its
/// id names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassTable {
    classes: Vec<ClassSemanticInfo>,
    /// Shared with native lowering, which asks for ids by type throughout.
    by_type: Arc<HashMap<ClassType<ResolvedType>, ClassId>>,
    /// The first class each name fits: its own name, or its declaration's
    /// name when it takes no type arguments.
    by_name: HashMap<String, ClassId>,
    by_declaration: HashMap<String, Vec<ClassId>>,
}

impl ClassTable {
    pub fn by_id(&self, id: ClassId) -> Option<&ClassSemanticInfo> {
        self.classes.get(id.0)
    }

    pub fn id_of(&self, class: &ClassType<ResolvedType>) -> Option<ClassId> {
        self.by_type.get(class).copied()
    }

    pub fn id_named(&self, name: &str) -> Option<ClassId> {
        self.by_name.get(name).copied()
    }

    /// The instances of the declaration `name`, in id order.
    pub fn declared(&self, name: &str) -> impl Iterator<Item = &ClassSemanticInfo> {
        let ids = self.by_declaration.get(name).into_iter().flatten();
        ids.map(|id| &self.classes[id.0])
    }

    pub(crate) fn ids_by_type(&self) -> Arc<HashMap<ClassType<ResolvedType>, ClassId>> {
        Arc::clone(&self.by_type)
    }
}

impl From<Vec<ClassSemanticInfo>> for ClassTable {
    fn from(classes: Vec<ClassSemanticInfo>) -> Self {
        let mut by_type = HashMap::default();
        let mut by_name = HashMap::default();
        let mut by_declaration = HashMap::<String, Vec<ClassId>>::default();
        for (index, class) in classes.iter().enumerate() {
            assert_eq!(class.id, ClassId(index), "a class stands at its id");
            by_type
                .entry(ClassType::new(
                    class.declaration_name.clone(),
                    class.arguments.clone(),
                ))
                .or_insert(class.id);
            by_name.entry(class.name.clone()).or_insert(class.id);
            if class.arguments.is_empty() {
                by_name
                    .entry(class.declaration_name.clone())
                    .or_insert(class.id);
            }
            by_declaration
                .entry(class.declaration_name.clone())
                .or_default()
                .push(class.id);
        }
        Self {
            classes,
            by_type: Arc::new(by_type),
            by_name,
            by_declaration,
        }
    }
}

impl Deref for ClassTable {
    type Target = [ClassSemanticInfo];

    fn deref(&self) -> &Self::Target {
        &self.classes
    }
}

impl<'a> IntoIterator for &'a ClassTable {
    type Item = &'a ClassSemanticInfo;
    type IntoIter = std::slice::Iter<'a, ClassSemanticInfo>;

    fn into_iter(self) -> Self::IntoIter {
        self.classes.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(id: usize, name: &str, arguments: Vec<ResolvedType>) -> ClassSemanticInfo {
        let (declaration, _) = name.split_once('<').unwrap_or((name, ""));
        ClassSemanticInfo {
            id: ClassId(id),
            declaration_name: declaration.to_string(),
            name: name.to_string(),
            arguments,
            is_open: false,
            parent: None,
            ancestors: Vec::new(),
            builtin_interfaces: Vec::new(),
            properties: Vec::new(),
        }
    }

    #[test]
    fn finds_a_class_by_its_type_name_id_and_declaration() {
        let table = ClassTable::from(vec![
            class(0, "Box<string>", vec![ResolvedType::String]),
            class(1, "Box<bool>", vec![ResolvedType::Bool]),
            class(2, "User", Vec::new()),
            // A program that declares a class twice is still analyzed.
            class(3, "Box<Bytes>", vec![ResolvedType::Bytes]),
        ]);
        let boxed = ClassType::new("Box", vec![ResolvedType::Bool]);

        assert_eq!(table.id_of(&boxed), Some(ClassId(1)));
        assert_eq!(table.id_of(&ClassType::new("Box", Vec::new())), None);
        assert_eq!(table.id_named("Box<bool>"), Some(ClassId(1)));
        // A generic declaration names no single class.
        assert_eq!(table.id_named("Box"), None);
        assert_eq!(table.id_named("User"), Some(ClassId(2)));
        assert_eq!(table.by_id(ClassId(2)).unwrap().name, "User");
        assert!(table.by_id(ClassId(4)).is_none());
        let ids = |name| table.declared(name).map(|class| class.id.0);
        assert_eq!(ids("Box").collect::<Vec<_>>(), [0, 1, 3]);
        assert_eq!(ids("User").collect::<Vec<_>>(), [2]);
        assert_eq!(ids("Missing").count(), 0);
    }
}
