use crate::collections::HashMap;

use crate::ast::MemberAccess;
use crate::numeric::IntegerValue;
use crate::source::{SourceId, Span};
use crate::types::{ClassType, ResolvedType, TypeId, TypeRef};

#[derive(
    serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub struct BindingId(pub usize);

#[derive(
    serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub struct ClosureId {
    pub source: SourceId,
    pub start: usize,
    pub end: usize,
    pub expansion: crate::source::ExpansionId,
}

impl ClosureId {
    pub const fn from_span(span: Span) -> Self {
        Self {
            source: span.source,
            start: span.start,
            end: span.end,
            expansion: span.expansion,
        }
    }

    pub const fn span(self) -> Span {
        Span {
            source: self.source,
            start: self.start,
            end: self.end,
            expansion: self.expansion,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LexicalOwner {
    TopLevel,
    Callable(Span),
    Closure(ClosureId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindingKind {
    FunctionParameter,
    MethodParameter,
    ClosureParameter,
    Local,
    GroupedLocal,
    ForeachFirst,
    ForeachValue,
    MatchBinding,
    CatchBinding,
    GivenBinding,
    LoopBinding,
    ClosureCapture,
    MethodReceiver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindingOwnership {
    Owned,
    ReadonlyBorrow,
    WritableBorrow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingDeclaration {
    pub id: BindingId,
    pub name: String,
    /// Source declaration location. Synthetic identities such as the method
    /// receiver deliberately have no invented source declaration span.
    pub span: Option<Span>,
    pub kind: BindingKind,
    pub writable: bool,
    pub ownership: BindingOwnership,
    pub owner: LexicalOwner,
    pub source_type: Option<ResolvedType>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingResolution {
    pub declarations_by_id: HashMap<BindingId, BindingDeclaration>,
    pub uses_by_span: HashMap<Span, BindingId>,
    pub declaration_by_span: HashMap<Span, BindingId>,
    pub closure_owners: HashMap<ClosureId, LexicalOwner>,
    pub lexical_parents: HashMap<LexicalOwner, LexicalOwner>,
}

impl BindingResolution {
    /// Adds what the check of one body resolved.
    pub(crate) fn join(&mut self, found: Self, numbers: &crate::numbering::Renumbering) {
        use crate::numbering::Numbered;
        let Self {
            mut declarations_by_id,
            mut uses_by_span,
            mut declaration_by_span,
            closure_owners,
            lexical_parents,
        } = found;
        if !numbers.is_identity() {
            declarations_by_id.renumber(numbers);
            uses_by_span.renumber(numbers);
            declaration_by_span.renumber(numbers);
        }
        self.declarations_by_id.extend(declarations_by_id);
        self.uses_by_span.extend(uses_by_span);
        self.declaration_by_span.extend(declaration_by_span);
        self.closure_owners.extend(closure_owners);
        self.lexical_parents.extend(lexical_parents);
    }

    pub fn receiver_for_callable(&self, span: Span) -> Option<BindingId> {
        self.declarations_by_id.values().find_map(|binding| {
            (binding.kind == BindingKind::MethodReceiver
                && binding.owner == LexicalOwner::Callable(span))
            .then_some(binding.id)
        })
    }
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub id: BindingId,
    pub kind: BindingKind,
    pub ownership: BindingOwnership,
    pub owner: LexicalOwner,
    pub writable: bool,
    pub ty: TypeId,
    pub declared_ty: TypeId,
    pub int_constant: Option<IntegerValue>,
    pub string_constant: Option<String>,
}

impl Binding {
    pub fn unresolved(
        writable: bool,
        ty: TypeId,
        declared_ty: TypeId,
        int_constant: Option<IntegerValue>,
        string_constant: Option<String>,
    ) -> Self {
        Self {
            id: BindingId(usize::MAX),
            kind: BindingKind::Local,
            ownership: BindingOwnership::Owned,
            owner: LexicalOwner::TopLevel,
            writable,
            ty,
            declared_ty,
            int_constant,
            string_constant,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClassInfo {
    pub declaration: Span,
    pub is_open: bool,
    pub parent: Option<ClassType<TypeId>>,
    pub parent_span: Option<Span>,
    pub type_params: Vec<TypeParamInfo>,
    pub properties: HashMap<String, PropertyInfo>,
    pub static_properties: HashMap<String, StaticPropertyInfo>,
    pub constants: HashMap<String, ConstantInfo>,
    pub methods: HashMap<String, MethodInfo>,
    pub members: HashMap<String, MemberDeclaration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BuiltinInterface {
    Displayable,
    Error,
}

#[derive(Debug, Clone)]
pub struct TypeParamInfo {
    pub name: String,
    pub constraints: Vec<TypeRef>,
}

#[derive(Debug, Clone)]
pub struct MemberDeclaration {
    pub kind: MemberKind,
    pub span: crate::source::Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    InstanceProperty,
    StaticProperty,
    Constant,
    InstanceMethod,
    StaticMethod,
    PromotedProperty,
}

impl MemberKind {
    pub const fn description(self) -> &'static str {
        match self {
            Self::InstanceProperty => "instance property",
            Self::StaticProperty => "static property",
            Self::Constant => "class constant",
            Self::InstanceMethod => "instance method",
            Self::StaticMethod => "static method",
            Self::PromotedProperty => "promoted property",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PropertyInfo {
    pub access: MemberAccess,
    pub writable: bool,
    pub borrowed_source: Option<crate::types::RetainedFieldAccess>,
    pub ty: TypeId,
    pub init_state: PropertyInitState,
    pub declaration_span: Span,
    pub hooks: Option<PropertyHooksInfo>,
}

impl PropertyInfo {
    pub fn permits_write_through(&self) -> bool {
        crate::types::RetainedFieldAccess::permits_write_through(
            self.borrowed_source,
            self.writable,
        )
    }
}

#[derive(Debug, Clone)]
pub struct PropertyHooksInfo {
    pub storage: Option<crate::property_hooks::PropertyHookStorage>,
    pub is_open: bool,
    pub is_override: bool,
    pub getter: Option<PropertyAccessorInfo>,
    pub setter: Option<PropertyAccessorInfo>,
}

#[derive(Debug, Clone, Copy)]
pub struct PropertyAccessorInfo {
    pub declaration: Span,
    pub receiver_mode: ReceiverMode,
}

#[derive(Debug, Clone)]
pub struct StaticPropertyInfo {
    pub access: MemberAccess,
    pub writable: bool,
    pub ty: TypeId,
    pub hooks: Option<PropertyHooksInfo>,
}

#[derive(Debug, Clone)]
pub struct ConstantInfo {
    pub access: MemberAccess,
    pub ty: TypeId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyInitState {
    Uninitialized,
    HasInitializer,
    PromotedParameter,
}

#[derive(Debug, Clone)]
pub struct ParamInfo {
    pub name: String,
    pub ty: TypeId,
    pub take: bool,
    pub writable: bool,
    /// Whether the argument is the caller's writable place, which the call
    /// lends to the callee so its writes reach the caller: every `writable`
    /// parameter except a promoted constructor parameter, where `writable`
    /// makes the property writable (Decision 0083). Andrew's ruling of
    /// 2026-11-21, "Writable always borrows (Recommended)".
    pub lends_storage: bool,
    pub has_default: bool,
    /// The default as authored, on one line, when the declaring source text
    /// is available. Presentation only: `has_default` decides binding.
    pub default: Option<String>,
    /// The authored parameter, absent for compiler-supplied parameters.
    pub declaration: Option<Span>,
}

#[derive(Debug, Clone)]
pub struct FunctionInfo {
    pub declaration: Span,
    pub type_params: Vec<TypeParamInfo>,
    pub params: Vec<ParamInfo>,
    pub return_ty: TypeId,
    pub return_borrow: Option<ReturnBorrow>,
    pub checked_effects: Vec<TypeId>,
}

#[derive(Debug, Clone)]
pub struct MethodInfo {
    pub declaration: Span,
    pub is_open: bool,
    pub is_override: bool,
    pub virtual_root: Option<Span>,
    pub access: MemberAccess,
    pub receiver_mode: Option<ReceiverMode>,
    pub return_borrow: Option<ReturnBorrow>,
    pub is_static: bool,
    pub enclosing_type_bindings: HashMap<String, TypeId>,
    pub type_params: Vec<TypeParamInfo>,
    pub params: Vec<ParamInfo>,
    pub return_ty: TypeId,
    pub checked_effects: Vec<TypeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReturnBorrow {
    pub source: BorrowSource,
    pub writable: bool,
    pub kind: crate::types::ReturnBorrowKind,
    pub lifetime: crate::types::RetainedLifetime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowSource {
    Receiver,
    Parameter(usize),
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReceiverMode {
    Readonly,
    Writable,
    Consuming,
}

impl ReceiverMode {
    pub fn from_declaration(method: &crate::ast::FunctionDecl) -> Self {
        if method.consuming_this {
            Self::Consuming
        } else if method.has_writable_receiver() {
            Self::Writable
        } else {
            Self::Readonly
        }
    }

    pub const fn is_writable(self) -> bool {
        matches!(self, Self::Writable)
    }

    pub const fn is_consuming(self) -> bool {
        matches!(self, Self::Consuming)
    }

    pub const fn can_override(self, required: Self) -> bool {
        matches!(
            (self, required),
            (Self::Readonly, Self::Readonly | Self::Writable)
                | (Self::Writable, Self::Writable)
                | (Self::Consuming, Self::Consuming)
        )
    }
}

#[derive(Debug, Default, Clone)]
pub struct ScopeStack {
    scopes: Vec<HashMap<String, Binding>>,
}

impl ScopeStack {
    pub fn new() -> Self {
        Self {
            scopes: vec![HashMap::default()],
        }
    }

    pub fn push(&mut self) {
        self.scopes.push(HashMap::default());
    }

    pub fn pop(&mut self) {
        self.scopes.pop();
    }

    pub fn declare(&mut self, name: String, binding: Binding) -> bool {
        if let Some(scope) = self.scopes.last_mut() {
            if scope.contains_key(&name) {
                return false;
            }
            scope.insert(name, binding);
            true
        } else {
            false
        }
    }

    pub fn contains_in_current_scope(&self, name: &str) -> bool {
        self.scopes
            .last()
            .is_some_and(|scope| scope.contains_key(name))
    }

    pub fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }

    pub fn lookup_mut(&mut self, name: &str) -> Option<&mut Binding> {
        self.scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.get_mut(name))
    }

    pub fn replace_types_from_branches<F>(&mut self, branches: &[ScopeStack], mut merge_type: F)
    where
        F: FnMut(TypeId, TypeId) -> TypeId,
    {
        for (scope_index, scope) in self.scopes.iter_mut().enumerate() {
            for (name, binding) in scope.iter_mut() {
                let mut merged = None;
                for branch in branches {
                    let Some(branch_binding) = branch
                        .scopes
                        .get(scope_index)
                        .and_then(|scope| scope.get(name))
                    else {
                        continue;
                    };

                    merged = Some(match merged {
                        Some(current) => merge_type(current, branch_binding.ty),
                        None => branch_binding.ty,
                    });
                }

                if let Some(ty) = merged {
                    binding.ty = ty;
                }
            }
        }
    }
}
