//! Errors about names nothing declares, with the declared name that was
//! probably meant.

use super::*;
use crate::arg_binding::{closest_name, unambiguous_name_suggestion};

/// The type names a program can write without declaring them.
const BUILT_IN_TYPE_NAMES: &[&str] = &[
    "int",
    "int8",
    "int16",
    "int32",
    "int64",
    "uint8",
    "uint16",
    "uint32",
    "uint64",
    "float",
    "float32",
    "float64",
    "string",
    "bool",
    "void",
    "mixed",
    "Bytes",
    "List",
    "Dictionary",
    "Set",
    "SortedDictionary",
    "SortedSet",
    "PriorityQueue",
    "Deque",
    "SharedReference",
    "WeakReference",
    "WritableSharedReference",
    "WritableWeakReference",
];

fn unknown_name<'a>(
    code: &'static str,
    kind: &str,
    written: &str,
    known: impl Iterator<Item = &'a str>,
    span: Span,
) -> Diagnostic {
    let diagnostic = Diagnostic::new(code, format!("unknown {kind} `{written}`"), span);
    match closest_name(written, known) {
        Some(name) if name.contains('\\') && !written.contains('\\') => {
            diagnostic.with_help(format!("import it with `use {name};`"))
        }
        Some(name) => diagnostic.with_help(format!("did you mean `{name}`?")),
        None => diagnostic,
    }
}

impl Checker<'_> {
    pub(super) fn report_unknown_class(&mut self, name: &str, span: Span) {
        let known = self.classes.keys().map(String::as_str);
        let diagnostic = unknown_name("E0305", "class", name, known, span);
        self.diagnostics.push(diagnostic);
    }

    pub(super) fn report_unknown_type(&mut self, name: &str, span: Span) {
        let known = (self.classes.keys().map(String::as_str))
            .chain(self.enums.keys().map(String::as_str))
            .chain(self.interface_definitions.keys().map(String::as_str))
            .chain(BUILT_IN_TYPE_NAMES.iter().copied());
        let diagnostic = unknown_name("E0401", "type", name, known, span);
        self.diagnostics.push(diagnostic);
    }

    /// Reports `ty` where only an interface can stand.
    pub(super) fn report_not_an_interface(&mut self, ty: &TypeRef, span: Span) {
        let declared = self.interface_definitions.contains_key(&ty.name)
            || self.classes.contains_key(&ty.name)
            || self.enums.contains_key(&ty.name)
            || BUILT_IN_TYPE_NAMES.contains(&&*ty.name);
        let diagnostic = if declared || ty.function.is_some() {
            Diagnostic::new("E0750", format!("`{ty}` is not an interface"), span)
                .with_help("name an interface here; a class inherits a class with `extends`")
        } else {
            let known = self.interface_definitions.keys().map(String::as_str);
            unknown_name("E0750", "interface", &ty.name, known, span)
        };
        self.diagnostics
            .push(diagnostic.with_title("Interface Type Is Required"));
    }

    pub(super) fn report_unknown_function(&mut self, name: &str, span: Span) {
        let known = (self.functions.keys().map(String::as_str))
            .chain(Builtin::ALL.iter().map(|builtin| builtin.name()));
        let diagnostic = unknown_name("E0309", "function", name, known, span);
        self.diagnostics.push(diagnostic);
    }

    /// A constant whose own declaration is wrong is reported there alone.
    pub(super) fn report_unknown_constant(&mut self, name: &str, span: Span) {
        let declared = || {
            self.program.items.iter().filter_map(|item| match item {
                Item::Constant(constant) => Some(constant.name.as_str()),
                _ => None,
            })
        };
        if declared().any(|constant| constant == name) {
            return;
        }
        // The value of a constant is also computed, which found it unknown.
        if (self.diagnostics.iter()).any(|found| found.code == "E0491" && found.span == span) {
            return;
        }
        let diagnostic = unknown_name("E0491", "constant", name, declared(), span);
        self.diagnostics.push(diagnostic);
    }

    /// Reports a member that neither `class` nor a class it extends has.
    /// `names` gives the members of one class that could have been meant.
    pub(super) fn report_unknown_member(
        &mut self,
        code: &'static str,
        kind: &str,
        class: &str,
        member: &str,
        names: fn(&ClassInfo) -> Vec<&String>,
        span: Span,
    ) {
        let mut known = Vec::new();
        let mut next = self.classes.get(class);
        while let Some(class) = next {
            known.extend(names(class).into_iter().map(String::as_str));
            next = (class.parent.as_ref()).and_then(|parent| self.classes.get(&parent.name));
        }
        let diagnostic = Diagnostic::new(code, format!("unknown {kind} `{class}::{member}`"), span);
        let diagnostic = match closest_name(member, known.into_iter()) {
            Some(name) => diagnostic.with_help(format!("did you mean `{name}`?")),
            None => diagnostic,
        };
        self.diagnostics.push(diagnostic);
    }

    pub(super) fn report_unknown_enum_case(
        &mut self,
        definition: &EnumDefinition,
        case: &str,
        span: Span,
    ) {
        let cases: Vec<&str> = (definition.cases.iter())
            .map(|case| case.name.as_str())
            .collect();
        let diagnostic = Diagnostic::new(
            "E0574",
            format!("unknown case `{}::{case}`", definition.name),
            span,
        )
        .with_title("Unknown Enum Case");
        self.diagnostics
            .push(match unambiguous_name_suggestion(case, &cases) {
                Some(name) => diagnostic
                    .with_help(format!("did you mean `{}::{name}`?", definition.name))
                    .with_fix(span, name),
                None => diagnostic.with_help(format!(
                    "the cases of `{}` are `{}`",
                    definition.name,
                    cases.join("`, `")
                )),
            });
    }
}
