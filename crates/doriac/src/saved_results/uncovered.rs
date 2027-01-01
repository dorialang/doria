//! Checks that a key covers what code is made from: everything that it leaves
//! out is changed, and the code has to stay the same.

use std::sync::{Mutex, PoisonError};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

use super::declarations::{Program, Table};
use super::identity::Identities;
use super::key::Mentions;
use super::Homes;
use crate::collections::HashSet;
use crate::mir;

/// `function` without what `saved_results` leaves out of its header.
fn header(function: &mir::Function) -> mir::Function {
    let named = (function.params.iter()).map(|parameter| parameter.0 + 1);
    let named = named.max().unwrap_or(0);
    let mut header = function.clone();
    header.source_span = Default::default();
    header.locals.truncate(named);
    header.blocks.clear();
    header.unsafe_regions.clear();
    header.structure = Default::default();
    header
}

/// Changes every value in `value`. What is empty takes the value that `other`,
/// a row of the same table, has there.
fn change(value: &mut Value, other: Option<&Value>, unchanged: &HashSet<String>) {
    let empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
    if let (true, Some(other)) = (empty, other) {
        *value = other.clone();
        return;
    }
    match value {
        Value::Null => {}
        Value::Bool(value) => *value = !*value,
        Value::Number(number) => {
            *number = match (number.as_u64(), number.as_i64()) {
                (Some(0), _) => 1.into(),
                (Some(number), _) => (number - 1).into(),
                (None, Some(number)) => (number + 1).into(),
                (None, None) => serde_json::Number::from_f64(0.5).unwrap(),
            }
        }
        Value::String(text) if !unchanged.contains(text) => text.push('~'),
        Value::String(_) => {}
        Value::Array(items) => {
            for item in items {
                change(item, None, unchanged);
            }
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                change(field, other.and_then(|other| other.get(name)), unchanged);
            }
        }
    }
}

/// Every row with other contents, and one row more.
fn changed<T: Serialize + DeserializeOwned>(rows: &[T]) -> Vec<T> {
    /// The names of variants, which are strings too and must stay.
    static VARIANTS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut values = (rows.iter().map(serde_json::to_value))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    if let Some(mut added) = values.last().cloned() {
        added["id"] = values.len().into();
        values.push(added);
    }
    (values.iter().enumerate())
        .map(|(row, value)| loop {
            let mut variants = VARIANTS.lock().unwrap_or_else(PoisonError::into_inner);
            let variants = variants.get_or_insert_default();
            let mut value = value.clone();
            change(&mut value, values.get(row ^ 1), variants);
            // A row holds its own number, wherever it is.
            value["id"] = values[row]["id"].clone();
            match serde_json::from_value(value) {
                Ok(row) => break row,
                Err(error) => {
                    let error = error.to_string();
                    let name = (error.strip_prefix("unknown variant `"))
                        .and_then(|rest| rest.split_once("~`"))
                        .unwrap_or_else(|| panic!("{error}"));
                    assert!(variants.insert(name.0.to_owned()), "{error}");
                }
            }
        })
        .collect()
}

/// Copies the rows that `covered` tells of, and the length of a table that is
/// covered as a whole.
fn copy_rows(to: &mut mir::Program, from: &mir::Program, covered: &impl Fn(Table) -> Vec<bool>) {
    fn copy<T: Clone>(to: &mut Vec<T>, from: &[T], covered: Vec<bool>) {
        let (whole, rows) = covered.split_last().expect("a table has a place");
        for (row, _) in rows.iter().enumerate().filter(|(_, covered)| **covered) {
            to[row] = from[row].clone();
        }
        if *whole {
            to.truncate(from.len());
            to.extend_from_slice(&from[to.len()..]);
        }
    }
    macro_rules! copy {
        ($($rows:ident $table:ident;)*) => {
            $(copy(&mut to.$rows, &from.$rows, covered(Table::$table));)*
        };
    }
    copy! {
        functions Functions;
        classes Classes;
        enums Enums;
        collection_types CollectionTypes;
        interface_types InterfaceTypes;
        interface_vtables InterfaceVtables;
        statics Statics;
        constants Constants;
        error_descriptors ErrorDescriptors;
        function_types FunctionTypes;
        closure_descriptors ClosureDescriptors;
        closure_environment_layouts ClosureEnvironmentLayouts;
        foreign_aggregates ForeignAggregates;
        pointer_types PointerTypes;
    }
}

/// `program` with every declaration changed.
fn with_changed_declarations(program: &mir::Program) -> mir::Program {
    mir::Program {
        functions: changed(&program.functions),
        classes: changed(&program.classes),
        enums: changed(&program.enums),
        collection_types: changed(&program.collection_types),
        interface_types: changed(&program.interface_types),
        interface_vtables: changed(&program.interface_vtables),
        statics: changed(&program.statics),
        constants: changed(&program.constants),
        error_descriptors: changed(&program.error_descriptors),
        function_types: changed(&program.function_types),
        closure_descriptors: changed(&program.closure_descriptors),
        closure_environment_layouts: changed(&program.closure_environment_layouts),
        foreign_aggregates: changed(&program.foreign_aggregates),
        pointer_types: changed(&program.pointer_types),
        ..program.clone()
    }
}

/// A program in which only what a key covers is as it was.
pub(crate) struct Uncovered<'a> {
    keys: Program<'a>,
    /// The program without what no key covers.
    pub(crate) headers: mir::Program,
    changed: mir::Program,
    others_changed: mir::Program,
}

impl<'a> Uncovered<'a> {
    /// Every table has one row more than in `program`. `keep_lengths` can
    /// shorten those whose length the backend covers in another way.
    pub(crate) fn new(
        program: &mir::Program,
        identities: &'a Identities,
        keep_lengths: impl FnOnce(&mut mir::Program),
    ) -> Self {
        let mut headers = program.clone();
        headers.sources.clear();
        headers.readable = Default::default();
        headers.escape = Default::default();
        headers.functions = program.functions.iter().map(header).collect();
        for closure in &mut headers.closure_descriptors {
            closure.debug_identity = "another place".into();
        }
        let mut changed = with_changed_declarations(&headers);
        keep_lengths(&mut changed);
        Self {
            keys: Program::new(program, identities, Homes::default()),
            others_changed: changed.clone(),
            headers,
            changed,
        }
    }

    /// Runs `lower` with every declaration changed that a key with these
    /// `mentions` leaves out. `function` is what the key is for.
    pub(crate) fn lower<T>(
        &mut self,
        mentions: &Mentions,
        function: Option<&mir::Function>,
        lower: impl FnOnce(&mir::Program, Identities) -> T,
    ) -> T {
        let covered = self.keys.covered_rows(mentions);
        copy_rows(&mut self.others_changed, &self.headers, &covered);
        if let Some(function) = function {
            self.others_changed.functions[function.id.0] = function.clone();
        }
        let identities = (self.keys.identities()).uncovered(&self.others_changed, &covered);
        let lowered = lower(&self.others_changed, identities);
        copy_rows(&mut self.others_changed, &self.changed, &covered);
        lowered
    }
}

/// The MIR of every native example.
pub(crate) fn examples() -> Vec<mir::Program> {
    let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/native");
    let programs = (std::fs::read_dir(examples).unwrap())
        .map(|file| file.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "doria")
        })
        .filter_map(|path| {
            let source = std::fs::read_to_string(&path).unwrap();
            crate::lower_source_to_mir(path.display().to_string(), source).ok()
        })
        .collect::<Vec<_>>();
    assert!(programs.len() > 100, "{} examples", programs.len());
    programs
}

/// Runs `check` for every program, a few at a time.
pub(crate) fn for_each(programs: &[mir::Program], check: impl Fn(&mir::Program) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(program) =
                    programs.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    check(program);
                }
            });
        }
    });
}
