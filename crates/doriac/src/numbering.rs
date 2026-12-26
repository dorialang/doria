//! Numbers that one body's check hands out, and what they become.
//!
//! Bodies checked at the same time number their new types and bindings
//! without knowing of each other. When their findings join, one body after
//! another in source order, every number becomes the one it would have had if
//! one checker had checked all bodies in turn. Results are therefore the same
//! for every number of workers.

use crate::collections::{HashMap, HashSet};
use crate::source::Span;
use crate::symbols::{BindingId, ClosureId, FunctionInfo, LexicalOwner};
use crate::types::{NominalType, SemanticFunctionType, TypeId, TypeRenumbering};
use std::hash::Hash;

pub(crate) struct Renumbering {
    pub(crate) types: TypeRenumbering,
    /// Bindings with a number below this one were settled.
    pub(crate) settled_bindings: usize,
    pub(crate) found_bindings: usize,
    /// The number that the first new binding gets.
    pub(crate) first_binding: usize,
}

impl Renumbering {
    /// Whether every number stays as it is.
    pub(crate) fn is_identity(&self) -> bool {
        self.types.is_identity()
            && (self.found_bindings == 0 || self.settled_bindings == self.first_binding)
    }
}

/// What a body's check may record. A type that holds no type or binding
/// number says so with [`unnumbered`].
pub(crate) trait Numbered {
    fn renumber(&mut self, numbers: &Renumbering);
}

macro_rules! unnumbered {
    ($($ty:ty),* $(,)?) => {
        $(impl $crate::numbering::Numbered for $ty {
            fn renumber(&mut self, _: &$crate::numbering::Renumbering) {}
        })*
    };
}
pub(crate) use unnumbered;

/// Renumbers the named fields. The pattern lists every field, so that a new
/// one cannot be forgotten.
macro_rules! numbered {
    ($($ty:ty { $($field:ident),* $(,)? $(; $($rest:ident),* $(,)?)? })*) => {
        $(impl $crate::numbering::Numbered for $ty {
            fn renumber(&mut self, numbers: &$crate::numbering::Renumbering) {
                let Self { $($field,)* $($($rest: _,)*)? } = self;
                $($crate::numbering::Numbered::renumber($field, numbers);)*
            }
        })*
    };
}
pub(crate) use numbered;

unnumbered!(
    (),
    bool,
    u32,
    u128,
    String,
    Span,
    ClosureId,
    LexicalOwner,
    crate::source::SourceId,
    crate::symbols::BindingKind,
    crate::symbols::ReturnBorrow,
    crate::symbols::TypeParamInfo,
    crate::types::ResolvedType,
    crate::types::IntegerType,
    crate::types::FloatType,
    crate::types::FunctionInvocationMode,
    crate::const_eval::ConstValue,
    crate::const_eval::ParameterDefaultKey,
    crate::control_flow::GivenSemanticInfo,
    crate::diagnostics::Diagnostic,
    crate::enums::EnumCaseSource,
);

impl Numbered for TypeId {
    fn renumber(&mut self, numbers: &Renumbering) {
        *self = numbers.types.renumber(*self);
    }
}

impl Numbered for BindingId {
    fn renumber(&mut self, numbers: &Renumbering) {
        if let Some(found) = self.0.checked_sub(numbers.settled_bindings) {
            if found < numbers.found_bindings {
                self.0 = numbers.first_binding + found;
            }
        }
    }
}

impl<T: Numbered> Numbered for Option<T> {
    fn renumber(&mut self, numbers: &Renumbering) {
        if let Some(value) = self {
            value.renumber(numbers);
        }
    }
}

impl<T: Numbered, E: Numbered> Numbered for Result<T, E> {
    fn renumber(&mut self, numbers: &Renumbering) {
        match self {
            Ok(value) => value.renumber(numbers),
            Err(error) => error.renumber(numbers),
        }
    }
}

impl<T: Numbered> Numbered for Vec<T> {
    fn renumber(&mut self, numbers: &Renumbering) {
        for value in self {
            value.renumber(numbers);
        }
    }
}

impl<K: Numbered + Eq + Hash, V: Numbered> Numbered for HashMap<K, V> {
    fn renumber(&mut self, numbers: &Renumbering) {
        *self = std::mem::take(self)
            .into_iter()
            .map(|(mut key, mut value)| {
                key.renumber(numbers);
                value.renumber(numbers);
                (key, value)
            })
            .collect();
    }
}

impl<K: Numbered + Eq + Hash> Numbered for HashSet<K> {
    fn renumber(&mut self, numbers: &Renumbering) {
        *self = std::mem::take(self)
            .into_iter()
            .map(|mut key| {
                key.renumber(numbers);
                key
            })
            .collect();
    }
}

macro_rules! numbered_tuple {
    ($($name:ident)*) => {
        impl<$($name: Numbered),*> Numbered for ($($name,)*) {
            #[allow(non_snake_case)]
            fn renumber(&mut self, numbers: &Renumbering) {
                let ($($name,)*) = self;
                $($name.renumber(numbers);)*
            }
        }
    };
}
numbered_tuple!(A B);
numbered_tuple!(A B C);
numbered_tuple!(A B C D);

impl<T: Numbered, const N: usize> Numbered for [T; N] {
    fn renumber(&mut self, numbers: &Renumbering) {
        for value in self {
            value.renumber(numbers);
        }
    }
}

impl<T: Numbered> Numbered for NominalType<T> {
    fn renumber(&mut self, numbers: &Renumbering) {
        self.arguments.renumber(numbers);
    }
}

impl<T: Numbered> Numbered for crate::enums::EnumType<T> {
    fn renumber(&mut self, numbers: &Renumbering) {
        self.arguments.renumber(numbers);
    }
}

impl Numbered for SemanticFunctionType<TypeId> {
    fn renumber(&mut self, numbers: &Renumbering) {
        self.renumber(&numbers.types);
    }
}

numbered! {
    FunctionInfo { params, return_ty, checked_effects; declaration, type_params, return_borrow }
    crate::symbols::ParamInfo {
        ty;
        name, take, writable, lends_storage, has_default, default, declaration,
    }
    crate::symbols::MethodInfo {
        enclosing_type_bindings, params, return_ty, checked_effects;
        declaration, is_open, is_override, virtual_root, access, receiver_mode, return_borrow,
        is_static, type_params,
    }
    crate::symbols::BindingDeclaration {
        id;
        name, span, kind, writable, ownership, owner, source_type,
    }
}
