use crate::lexer::StringQuoteKind;
use crate::source::{QualifiedNameRef, Span};
pub use crate::types::ForeignAbi;
use crate::types::TypeRef;

mod items;
pub mod transform;
pub mod visit;

pub use items::Items;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// `declare(<key>: "<value>");` directives, which precede every other
    /// source item (Decision 0148 section 25).
    pub directives: Vec<DeclareDirective>,
    pub namespace: Option<NamespaceDecl>,
    pub imports: Vec<UseDecl>,
    pub includes: Vec<IncludeDecl>,
    /// Every namespace-sensitive authored name, including nested type names and
    /// value references. Semantic facts attach canonical identities to these
    /// spans without editor tooling searching source text.
    pub qualified_names: Vec<QualifiedNameRef>,
    /// Source-preserving attributes attached to declaration targets. Keeping
    /// attachments in one ordered table lets tooling inspect every supported
    /// target without duplicating the authored application for promoted
    /// constructor parameters.
    pub attributes: Vec<AttributeAttachment>,
    /// Every `callee<A, B>(...)` whose type arguments are all plain or
    /// namespaced names, which also reads as comparisons (Decision 0105,
    /// Amendment: Type Arguments At The Call), with the reading this tree
    /// gives it. Name resolution chooses each reading once; a tree whose
    /// readings differ from that choice is parsed again with it.
    pub call_candidates: Vec<CallCandidate>,
    /// What the tokens use of the compiler's own modules that no resolved name
    /// shows.
    pub(crate) authored_uses: crate::compiler_known::AuthoredUses,
    pub items: Items,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeGroup {
    pub open_span: Span,
    pub attributes: Vec<AttributeRef>,
    pub comma_spans: Vec<Span>,
    pub close_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeRef {
    pub name: QualifiedNameRef,
    /// Canonical identity selected by name resolution. Authored segments stay
    /// untouched for editor ranges and source-preserving AST consumers.
    pub canonical_name: Option<String>,
    pub argument_list: Option<AttributeArgumentList>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeArgumentList {
    pub open_paren_span: Span,
    pub arguments: Vec<Argument>,
    pub comma_spans: Vec<Span>,
    pub close_paren_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeAttachment {
    pub groups: Vec<AttributeGroup>,
    pub target: AttributeTargetSyntax,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeTargetSyntax {
    pub kind: AttributeTargetKind,
    pub target_span: Span,
    pub name_span: Span,
    pub roles: Vec<AttributeTargetRole>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttributeTargetKind {
    Class,
    Enum,
    Interface,
    Trait,
    Function,
    Constant,
    Property,
    Method,
    Constructor,
    Destructor,
    ClassConstant,
    Parameter,
    EnumCase,
    EnumPayloadField,
    /// An `extern "C" { ... }` block (Decision 0148 section 18).
    ExternBlock,
    /// A function declared inside an `extern "C"` block.
    ForeignFunction,
    /// An `extern "C" struct` or `union` declaration.
    ForeignAggregate,
}

impl AttributeTargetKind {
    pub const fn protocol_name(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Enum => "enum",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Function => "function",
            Self::Constant => "constant",
            Self::Property => "property",
            Self::Method => "method",
            Self::Constructor => "constructor",
            Self::Destructor => "destructor",
            Self::ClassConstant => "classConstant",
            Self::Parameter => "parameter",
            Self::EnumCase => "enumCase",
            Self::EnumPayloadField => "enumPayloadField",
            Self::ExternBlock => "externBlock",
            Self::ForeignFunction => "foreignFunction",
            Self::ForeignAggregate => "foreignAggregate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttributeTargetRole {
    Declaration,
    Parameter,
    PromotedProperty,
}

impl AttributeTargetRole {
    pub const fn protocol_name(self) -> &'static str {
        match self {
            Self::Declaration => "declaration",
            Self::Parameter => "parameter",
            Self::PromotedProperty => "promotedProperty",
        }
    }
}

/// `declare(<key>: "<value>");`, a structured source directive (Decision 0028,
/// grammar from Decision 0148 section 25). The key and value stay authored;
/// semantic checking decides which keys and values exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclareDirective {
    pub keyword_span: Span,
    pub key: NameRef,
    pub value: String,
    pub value_span: Span,
    pub semicolon_span: Span,
    pub span: Span,
}

/// A `/** ... */` block immediately before a declaration (Decision 0148
/// section 27).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocComment {
    pub span: Span,
    /// The `@safety` section: the caller's obligations, when written.
    pub safety: Option<DocSection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSection {
    /// The tag through the end of its text.
    pub span: Span,
    /// The section's text with comment decoration removed.
    pub text: String,
}

/// An `extern "C" { ... }` block. Its declarations follow it in
/// [`Program::items`] as [`Item::Function`]s whose linkage names this block,
/// because they resolve as free functions of the enclosing namespace
/// (Decision 0148 section 15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternBlock {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub extern_span: Span,
    pub abi: ForeignAbi,
    pub open_brace_span: Span,
    pub close_brace_span: Span,
    pub documentation: Option<DocComment>,
    /// The span of each declaration in the block, in source order.
    pub declarations: Vec<Span>,
    pub span: Span,
}

#[derive(
    serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
pub enum ForeignAggregateKind {
    Struct,
    Union,
}

impl ForeignAggregateKind {
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Struct => "struct",
            Self::Union => "union",
        }
    }
}

/// `extern "C" struct Name { ... }`, `extern "C" union Name { ... }`, or the
/// incomplete `extern "C" struct Name;` (Decision 0148 sections 3 and 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignAggregateDecl {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub extern_span: Span,
    pub abi: ForeignAbi,
    pub kind: ForeignAggregateKind,
    pub keyword_span: Span,
    pub name: String,
    pub name_span: Span,
    /// `None` for an incomplete type declared without a body.
    pub fields: Option<Vec<ForeignFieldDecl>>,
    pub documentation: Option<DocComment>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignFieldDecl {
    pub ty: TypeRef,
    pub type_span: Span,
    pub name: String,
    pub name_span: Span,
    pub default: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceDecl {
    pub keyword_span: Span,
    pub name: QualifiedNameRef,
    pub semicolon_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseDecl {
    pub keyword_span: Span,
    pub prefix: Option<QualifiedNameRef>,
    pub group_separator_span: Option<Span>,
    pub group_open_span: Option<Span>,
    pub entries: Vec<UseEntry>,
    pub group_close_span: Option<Span>,
    pub comma_spans: Vec<Span>,
    pub semicolon_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseEntry {
    pub target: QualifiedNameRef,
    pub as_span: Option<Span>,
    pub alias: Option<NameRef>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRef {
    pub text: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeDecl {
    pub keyword_span: Span,
    pub raw: String,
    pub value: String,
    pub quote: StringQuoteKind,
    pub literal_span: Span,
    pub semicolon_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Item {
    Class(ClassDecl),
    Enum(EnumDecl),
    Interface(InterfaceDecl),
    Trait(TraitDecl),
    Function(FunctionDecl),
    Constant(ConstDecl),
    ExternBlock(ExternBlock),
    ForeignAggregate(ForeignAggregateDecl),
    Statement(Stmt),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDecl {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub name: String,
    pub name_span: Span,
    pub type_params: Vec<TypeParamDecl>,
    pub backing_type: Option<TypeRef>,
    pub cases: Vec<EnumCaseDecl>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumCaseDecl {
    pub name: String,
    pub name_span: Span,
    pub payload: Vec<EnumPayloadField>,
    pub backing_value: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumPayloadField {
    pub ty: TypeRef,
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitDecl {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub name: String,
    pub name_span: Span,
    pub type_params: Vec<TypeParamDecl>,
    pub syntax: TypeDeclarationSyntax,
    pub members: Vec<ClassMember>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceDecl {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub name: String,
    pub name_span: Span,
    pub type_params: Vec<TypeParamDecl>,
    pub parents: Vec<TypeRef>,
    pub requirements: Vec<FunctionDecl>,
    pub properties: Vec<PropertyDecl>,
    pub syntax: TypeDeclarationSyntax,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeDeclarationSyntax {
    pub keyword_span: Span,
    pub type_parameters: Option<DelimitedListSpans>,
    pub inheritance_keyword_span: Option<Span>,
    pub inheritance_type_spans: Vec<Span>,
    pub inheritance_comma_spans: Vec<Span>,
    pub open_brace_span: Span,
    pub close_brace_span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelimitedListSpans {
    pub open_span: Span,
    pub comma_spans: Vec<Span>,
    pub close_span: Span,
}

impl TypeDeclarationSyntax {
    pub fn synthetic(span: Span, inheritance_type_spans: Vec<Span>) -> Self {
        Self {
            keyword_span: span,
            type_parameters: None,
            inheritance_keyword_span: (!inheritance_type_spans.is_empty()).then_some(span),
            inheritance_type_spans,
            inheritance_comma_spans: Vec::new(),
            open_brace_span: span,
            close_brace_span: span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassDecl {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub is_open: bool,
    pub open_span: Option<Span>,
    pub name: String,
    pub name_span: Span,
    pub type_params: Vec<TypeParamDecl>,
    pub parent: Option<TypeRef>,
    pub extends_span: Option<Span>,
    pub parent_span: Option<Span>,
    pub modifier_prefix_span: Span,
    pub implements: Vec<InterfaceConformance>,
    pub syntax: TypeDeclarationSyntax,
    pub members: Vec<ClassMember>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceConformance {
    pub ty: TypeRef,
    pub condition: Option<NominalCondition>,
}

impl InterfaceConformance {
    pub fn unconditional(ty: TypeRef) -> Self {
        Self {
            ty,
            condition: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NominalCondition {
    pub keyword_span: Span,
    pub bounds: Vec<NominalBound>,
    pub delimiters: DelimitedListSpans,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NominalBound {
    pub subject: NameRef,
    pub implements_span: Span,
    pub interfaces: Vec<TypeRef>,
    pub type_spans: Vec<Span>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassMember {
    Property(PropertyDecl),
    Method(FunctionDecl),
    Constant(ConstDecl),
    Uses(TraitUse),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitUse {
    pub keyword_span: Span,
    pub traits: Vec<TypeRef>,
    pub type_spans: Vec<Span>,
    pub comma_spans: Vec<Span>,
    pub adaptations: Vec<TraitAdaptation>,
    pub open_brace_span: Option<Span>,
    pub close_brace_span: Option<Span>,
    pub semicolon_span: Option<Span>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitAdaptation {
    pub origin: TypeRef,
    pub origin_span: Span,
    pub separator_span: Span,
    pub method: NameRef,
    pub kind: TraitAdaptationKind,
    pub semicolon_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraitAdaptationKind {
    InsteadOf {
        keyword_span: Span,
        excluded: Vec<TypeRef>,
        type_spans: Vec<Span>,
        comma_spans: Vec<Span>,
    },
    Alias {
        keyword_span: Span,
        internal_span: Option<Span>,
        alias: Option<NameRef>,
    },
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberAccess {
    External,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyDecl {
    pub access: MemberAccess,
    pub open_span: Option<Span>,
    pub override_span: Option<Span>,
    pub is_static: bool,
    pub writable: bool,
    pub ty: TypeRef,
    pub name: String,
    pub name_span: Span,
    pub availability: Option<NominalCondition>,
    pub initializer: Option<Expr>,
    pub hooks: Vec<PropertyHook>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PropertyHookKind {
    Get,
    Set,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyHook {
    pub kind: PropertyHookKind,
    pub keyword_span: Span,
    pub writable_span: Option<Span>,
    /// Authored result-borrow declaration, independent of receiver writability.
    pub borrowed_span: Option<Span>,
    pub parameter: Option<Param>,
    pub throws: Option<ThrowsClause>,
    pub arrow_span: Option<Span>,
    /// Arrow bodies normalize to a single-statement block whose span starts at
    /// the authored arrow. A getter returns its expression; a setter executes it.
    pub body: FunctionBody,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstDecl {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub ty: Option<TypeRef>,
    pub name: String,
    pub name_span: Span,
    pub initializer: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionDecl {
    pub access: MemberAccess,
    pub access_span: Option<Span>,
    pub is_open: bool,
    pub open_span: Option<Span>,
    pub is_override: bool,
    pub override_span: Option<Span>,
    pub writable_this: bool,
    pub writable_span: Option<Span>,
    pub consuming_this: bool,
    pub consuming_span: Option<Span>,
    pub is_static: bool,
    pub static_span: Option<Span>,
    /// `unsafe function`: every call needs an unsafe context; the body is an
    /// ordinary context (Decision 0148 section 2).
    pub unsafe_span: Option<Span>,
    pub linkage: FunctionLinkage,
    pub documentation: Option<Box<DocComment>>,
    pub name: String,
    pub name_span: Span,
    pub type_params: Vec<TypeParamDecl>,
    pub params: Vec<Param>,
    pub return_type: Option<TypeRef>,
    pub throws: Option<ThrowsClause>,
    pub availability: Option<NominalCondition>,
    pub body: FunctionBody,
    pub syntax: Box<FunctionSyntax>,
    pub modifier_prefix_span: Span,
    pub span: Span,
}

impl FunctionDecl {
    /// Whether the method's `$this` is writable. Decision 0080: a destructor has exclusive writable
    /// access to the dying object, which nothing else can observe, without
    /// declaring `writable` (E0466 still rejects the modifier).
    pub fn has_writable_receiver(&self) -> bool {
        self.writable_this || (self.name == "__destruct" && !self.is_static)
    }
}

/// How a function is reached from outside Doria (Decision 0148).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunctionLinkage {
    Doria,
    /// `extern "C" function name(...) { ... }`: a Doria function with the
    /// target's C calling convention, reached by C through its address
    /// (section 12).
    CAbi {
        extern_span: Span,
        abi: Box<ForeignAbi>,
    },
    /// A declaration in the `extern "C"` block whose span this is (section
    /// 15). Its body is [`FunctionBody::Foreign`].
    Foreign {
        block: Span,
    },
}

impl FunctionLinkage {
    pub const fn is_doria(&self) -> bool {
        matches!(self, Self::Doria)
    }

    pub const fn is_foreign(&self) -> bool {
        matches!(self, Self::Foreign { .. })
    }

    pub const fn is_c_abi(&self) -> bool {
        matches!(self, Self::CAbi { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunctionBody {
    Block(Block),
    Requirement {
        semicolon_span: Span,
    },
    /// The bodyless declaration of a foreign symbol.
    Foreign {
        semicolon_span: Span,
    },
    Intrinsic {
        implementation: CompilerIntrinsic,
        span: Span,
    },
}

impl FunctionBody {
    pub fn as_block(&self) -> Option<&Block> {
        match self {
            Self::Block(block) => Some(block),
            Self::Requirement { .. } | Self::Foreign { .. } | Self::Intrinsic { .. } => None,
        }
    }

    pub fn as_block_mut(&mut self) -> Option<&mut Block> {
        match self {
            Self::Block(block) => Some(block),
            Self::Requirement { .. } | Self::Foreign { .. } | Self::Intrinsic { .. } => None,
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Self::Block(block) => block.span,
            Self::Requirement { semicolon_span } | Self::Foreign { semicolon_span } => {
                *semicolon_span
            }
            Self::Intrinsic { span, .. } => *span,
        }
    }

    pub fn statements(&self) -> &[Stmt] {
        self.as_block().map_or(&[], |block| &block.statements)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompilerIntrinsic {
    File(crate::compiler_known_stream::FileFunction),
    Readiness(crate::compiler_known_stream::ReadinessFunction),
    TransferPlan(crate::compiler_known_stream::TransferPlanFunction),
    TransferGroup(crate::compiler_known_stream::TransferGroupFunction),
    Time(crate::compiler_known_time::TimeFunction),
    Concurrency(crate::compiler_known_concurrency::ConcurrencyFunction),
    Term(crate::compiler_known_term::TermFunction),
    Text(crate::compiler_known_text::TextFunction),
    Process(crate::compiler_known_stream::ProcessFunction),
}

impl CompilerIntrinsic {
    pub const fn source_id(self) -> crate::source::SourceId {
        match self {
            Self::File(_)
            | Self::Readiness(_)
            | Self::TransferPlan(_)
            | Self::TransferGroup(_)
            | Self::Process(_) => crate::compiler_known_stream::SOURCE_ID,
            Self::Time(_) => crate::compiler_known_time::SOURCE_ID,
            Self::Concurrency(_) => crate::compiler_known_concurrency::SOURCE_ID,
            Self::Term(_) => crate::compiler_known_term::SOURCE_ID,
            Self::Text(
                crate::compiler_known_text::TextFunction::TextAt
                | crate::compiler_known_text::TextFunction::LineEnd,
            ) => crate::compiler_known_stream::SOURCE_ID,
            Self::Text(_) => crate::compiler_known_text::SOURCE_ID,
        }
    }

    pub fn may_block(self) -> bool {
        match self {
            Self::File(function) => function.may_block(),
            Self::Readiness(function) => function.may_block(),
            Self::TransferGroup(implementation) => {
                implementation
                    == crate::compiler_known_stream::TransferGroupFunction::NextCompletion
            }
            Self::Process(function) => function.may_block(),
            Self::Term(function) => {
                function == crate::compiler_known_term::TermFunction::AwaitEvent
            }
            Self::Time(_) | Self::TransferPlan(_) | Self::Concurrency(_) | Self::Text(_) => false,
        }
    }

    pub fn return_borrow(self) -> Option<crate::symbols::ReturnBorrow> {
        match self {
            Self::File(function) => function.return_borrow(),
            Self::Readiness(function) => function.return_borrow(),
            Self::TransferPlan(implementation) => implementation.return_borrow(),
            Self::TransferGroup(implementation) => implementation.return_borrow(),
            Self::Process(function) => function.return_borrow(),
            Self::Time(_) | Self::Concurrency(_) | Self::Term(_) | Self::Text(_) => None,
        }
    }

    pub(crate) fn retained_sources(self) -> Vec<crate::ownership::RetainedSource> {
        match self {
            Self::TransferPlan(function) => function.retained_sources(),
            Self::Readiness(function) => function.retained_sources(),
            Self::TransferGroup(function) => function.retained_sources(),
            Self::File(_)
            | Self::Time(_)
            | Self::Concurrency(_)
            | Self::Process(_)
            | Self::Term(_)
            | Self::Text(_) => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSyntax {
    pub keyword_span: Span,
    pub type_parameters: Option<DelimitedListSpans>,
    pub parameters: DelimitedListSpans,
    pub return_colon_span: Option<Span>,
    pub return_type_span: Option<Span>,
}

impl FunctionSyntax {
    pub fn synthetic(span: Span) -> Self {
        Self {
            keyword_span: span,
            type_parameters: None,
            parameters: DelimitedListSpans {
                open_span: span,
                comma_spans: Vec::new(),
                close_span: span,
            },
            return_colon_span: None,
            return_type_span: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThrowsClause {
    pub keyword_span: Span,
    pub entries: Vec<ThrowsEntry>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThrowsEntry {
    pub ty: TypeRef,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeParamDecl {
    pub name: String,
    pub constraints: Vec<TypeRef>,
    pub default_type: Option<TypeRef>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub constructor_role: ConstructorParameterRole,
    pub role_and_mode_prefix_span: Span,
    pub borrow_span: Option<Span>,
    pub take: bool,
    pub take_span: Option<Span>,
    pub writable: bool,
    pub writable_span: Option<Span>,
    pub ownership_modifier_insert: Span,
    pub ty: TypeRef,
    pub type_span: Span,
    pub name: String,
    pub name_span: Span,
    pub default: Option<Expr>,
    pub default_span: Option<Span>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstructorParameterRole {
    Ordinary,
    Promoted {
        access: MemberAccess,
        access_span: Option<Span>,
    },
    InheritedPropertyOverride {
        override_span: Span,
    },
    ConstructorOnly {
        parameter_span: Span,
    },
}

impl ConstructorParameterRole {
    pub const fn is_promoted(self) -> bool {
        matches!(self, Self::Promoted { .. })
    }

    pub const fn promoted_access(self) -> Option<MemberAccess> {
        match self {
            Self::Promoted { access, .. } => Some(access),
            Self::Ordinary
            | Self::InheritedPropertyOverride { .. }
            | Self::ConstructorOnly { .. } => None,
        }
    }

    pub const fn is_override(self) -> bool {
        matches!(self, Self::InheritedPropertyOverride { .. })
    }

    pub const fn is_constructor_only(self) -> bool {
        matches!(self, Self::ConstructorOnly { .. })
    }
}

/// The name written before a named call argument (`name: value`), with the
/// span of the identifier for diagnostics. `None` on an `Argument` means the
/// argument was supplied positionally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentName {
    pub text: String,
    pub span: Span,
}

/// A single call-site argument. Arguments are stored in source (written) order
/// regardless of the parameter each named argument binds to; name-resolution
/// binding (decision 0098) maps them onto parameters in a later step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Argument {
    pub name: Option<ArgumentName>,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub statements: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stmt {
    Block(Block),
    VarDecl(VarDecl),
    Assignment(Assignment),
    Echo {
        expr: Expr,
        span: Span,
    },
    Return {
        expr: Option<Expr>,
        span: Span,
    },
    Throw(ThrowStmt),
    Try(TryStmt),
    If(IfStmt),
    While(WhileStmt),
    DoWhile(DoWhileStmt),
    For(Box<ForStmt>),
    Break {
        span: Span,
    },
    Continue {
        span: Span,
    },
    Foreach(Box<ForeachStmt>),
    Increment(IncrementStmt),
    Expr {
        expr: Expr,
        span: Span,
    },
    /// `unsafe { ... }`: a lexical block that is an unsafe context (Decision
    /// 0148 section 2).
    Unsafe(UnsafeBlock),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsafeBlock {
    pub keyword_span: Span,
    pub block: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThrowStmt {
    pub keyword_span: Span,
    pub expr: Expr,
    pub semicolon_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TryStmt {
    pub keyword_span: Span,
    pub body: Block,
    pub catches: Vec<CatchClause>,
    pub finally: Option<TryFinally>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatchClause {
    pub keyword_span: Span,
    pub ty: TypeRef,
    pub ty_span: Span,
    pub binding: Option<CatchBinding>,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatchBinding {
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TryFinally {
    pub keyword_span: Span,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarDecl {
    pub writable: bool,
    pub ty: Option<TypeRef>,
    /// Local bindings in source order. A declaration always has at least one
    /// binding; grouped declarations keep one shared initializer here rather
    /// than cloning the expression for each name.
    pub bindings: Vec<VarBinding>,
    pub initializer: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarBinding {
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub target: Expr,
    pub op: AssignOp,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfStmt {
    pub given: Option<GivenPrelude>,
    pub condition: Expr,
    pub then_block: Block,
    pub else_branch: Option<ElseBranch>,
    pub finally: Option<ControlFlowFinally>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElseBranch {
    If(Box<IfStmt>),
    Block(Block),
}

impl ElseBranch {
    pub fn span(&self) -> Span {
        match self {
            ElseBranch::If(if_stmt) => if_stmt.span,
            ElseBranch::Block(block) => block.span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhileStmt {
    pub given: Option<GivenPrelude>,
    pub condition: Expr,
    pub body: Block,
    pub finally: Option<ControlFlowFinally>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoWhileStmt {
    pub body: Block,
    pub condition: Expr,
    pub semicolon_span: Option<Span>,
    pub finally: Option<ControlFlowFinally>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenPrelude {
    pub block: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlFlowFinally {
    pub keyword_span: Span,
    pub block: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForStmt {
    pub initializer: Option<ForInitializer>,
    pub condition: Option<Expr>,
    pub increment: Option<ForIncrement>,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForInitializer {
    VarDecl(VarDecl),
    Assignment(Assignment),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForIncrement {
    Increment(Box<IncrementStmt>),
    Assignment(Box<Assignment>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    ModAssign,
    ShiftLeftAssign,
    ShiftRightAssign,
    BitwiseAndAssign,
    BitwiseOrAssign,
    BitwiseXorAssign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncrementStmt {
    pub target: Expr,
    pub op: IncrementOp,
    pub position: IncrementPosition,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncrementOp {
    Increment,
    Decrement,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncrementPosition {
    Pre,
    Post,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeachStmt {
    pub iterable: Expr,
    pub first_binding: Option<ForeachBinding>,
    pub value_binding: ForeachBinding,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeachBinding {
    pub writable: bool,
    pub writable_span: Option<Span>,
    pub ty: Option<TypeRef>,
    pub type_span: Option<Span>,
    pub name: String,
    pub name_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureExpression {
    pub form: ClosureForm,
    pub keyword_span: Span,
    pub parameter_list_span: Span,
    pub parameters: Vec<ClosureParameter>,
    pub return_type: Option<ClosureReturnType>,
    pub captures: Option<ClosureCaptureClause>,
    pub body: ClosureBody,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosureForm {
    Arrow,
    AnonymousBlock,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureParameter {
    pub take: bool,
    pub take_span: Option<Span>,
    pub writable: bool,
    pub writable_span: Option<Span>,
    pub ty: TypeRef,
    pub type_span: Span,
    pub name: String,
    pub name_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureReturnType {
    pub colon_span: Span,
    pub ty: TypeRef,
    pub type_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureCaptureClause {
    pub keyword_span: Span,
    pub open_span: Span,
    pub close_span: Span,
    pub captures: Vec<ClosureCapture>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureCapture {
    pub mode: ClosureCaptureMode,
    pub modifier_span: Option<Span>,
    pub name: String,
    pub name_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosureCaptureMode {
    Readonly,
    Writable,
    Take,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosureBody {
    Expression {
        arrow_span: Span,
        expression: Box<Expr>,
    },
    Block(Block),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Variable {
        name: String,
        span: Span,
    },
    This {
        span: Span,
    },
    Identifier {
        name: String,
        span: Span,
    },
    String {
        value: String,
        span: Span,
    },
    InterpolatedString {
        parts: Vec<InterpolatedStringPart>,
        span: Span,
    },
    Int {
        value: String,
        span: Span,
    },
    Float {
        value: String,
        span: Span,
    },
    Bool {
        value: bool,
        span: Span,
    },
    Null {
        span: Span,
    },
    Array {
        elements: Vec<ArrayElement>,
        span: Span,
    },
    ArrayRepeat {
        value: Box<Expr>,
        count: Box<Expr>,
        span: Span,
    },
    Index {
        collection: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    PropertyAccess {
        object: Box<Expr>,
        property: String,
        member_span: Span,
        null_safe: bool,
        /// `take $this->field` moves a stored field out of a consumed receiver.
        take_span: Option<Span>,
        span: Span,
    },
    MethodCall {
        object: Box<Expr>,
        method: String,
        member_span: Span,
        /// `$value->method<T>(...)` (Decision 0105, Amendment: Type
        /// Arguments At The Call).
        type_arguments: Option<CallTypeArguments>,
        args: Vec<Argument>,
        argument_list_span: Span,
        null_safe: bool,
        span: Span,
    },
    IsType {
        expr: Box<Expr>,
        ty: TypeRef,
        span: Span,
    },
    FunctionCall {
        name: String,
        /// `name<T>(...)` (Decision 0105, Amendment: Type Arguments At The
        /// Call).
        type_arguments: Option<CallTypeArguments>,
        args: Vec<Argument>,
        span: Span,
    },
    CallableCall {
        callee: Box<Expr>,
        open_span: Span,
        args: Vec<Argument>,
        close_span: Span,
        argument_list_span: Span,
        span: Span,
    },
    StaticCall {
        qualifier: StaticQualifier,
        qualifier_span: Span,
        method: String,
        member_span: Span,
        member_sigil_span: Option<Span>,
        /// `Class::method<T>(...)` (Decision 0105, Amendment: Type Arguments
        /// At The Call).
        type_arguments: Option<CallTypeArguments>,
        args: Vec<Argument>,
        argument_list_span: Span,
        span: Span,
    },
    StaticMember {
        qualifier: StaticQualifier,
        qualifier_span: Span,
        member: String,
        member_span: Span,
        member_sigil_span: Option<Span>,
        span: Span,
    },
    New {
        class_type: TypeRef,
        args: Vec<Argument>,
        /// `true` for `shared new T(...)` (record 0106): the value is created
        /// directly under shared ownership and the expression's type is
        /// `SharedReference<T>`. Recorded explicitly here rather than
        /// reconstructed from an expected type.
        shared: bool,
        span: Span,
    },
    Grouped {
        expr: Box<Expr>,
        span: Span,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        span: Span,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
        span: Span,
    },
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        inclusive: bool,
        span: Span,
    },
    Match {
        scrutinee: Box<Expr>,
        mode: MatchMode,
        arms: Vec<MatchArm>,
        origin: MatchOrigin,
        span: Span,
    },
    When(Box<WhenExpression>),
    Closure(Box<ClosureExpression>),
    /// `unsafe(<expression>)`: exactly that expression is an unsafe context,
    /// and the form yields its value (Decision 0148 section 2).
    Unsafe {
        keyword_span: Span,
        expr: Box<Expr>,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhenExpression {
    pub given: Option<GivenPrelude>,
    pub result_type: Option<TypeRef>,
    pub branches: Vec<WhenBranch>,
    pub finally: Option<ControlFlowFinally>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhenBranch {
    pub condition: Option<Expr>,
    pub block: Block,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOrigin {
    Match,
    Ternary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMode {
    Borrowed,
    Consumed { take_span: Span },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    pub pattern: MatchPattern,
    pub guard: Option<MatchGuard>,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchGuard {
    pub condition: Expr,
    pub keyword_span: Span,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchPattern {
    Default {
        span: Span,
    },
    EnumCase {
        qualifier: String,
        qualifier_span: Span,
        case: String,
        case_span: Span,
        /// `None` ignores a payload. `Some` preserves an authored binding list,
        /// including an empty one, so semantic analysis can enforce exact arity.
        bindings: Option<Vec<MatchBinding>>,
        span: Span,
    },
    TypeBinding {
        ty: TypeRef,
        binding: MatchBinding,
        span: Span,
    },
    Expression(Expr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchBinding {
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticQualifier {
    Class(String),
    SelfType,
    Parent,
    InvalidStatic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpolatedStringPart {
    Text { value: String, span: Span },
    Expr(Expr),
}

/// The type arguments a call states, from `<` to `>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallTypeArguments {
    pub arguments: Vec<TypeRef>,
    pub span: Span,
}

/// One `callee<A, B>(...)` whose type arguments are all plain or namespaced
/// names: identified by its `<`, with the names and the reading the tree
/// that holds it gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallCandidate {
    pub open_span: Span,
    pub names: Vec<CandidateTypeName>,
    pub read_as: CallReading,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateTypeName {
    pub name: String,
    pub span: Span,
}

/// How a [`CallCandidate`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallReading {
    TypeArguments,
    Comparison,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayElement {
    pub key: Option<Expr>,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Negate,
    BitwiseNot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    ShiftLeft,
    ShiftRight,
    BitwiseAnd,
    BitwiseXor,
    BitwiseOr,
    Concat,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    And,
    Or,
    Xor,
    Coalesce,
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Expr::Variable { span, .. }
            | Expr::This { span }
            | Expr::Identifier { span, .. }
            | Expr::String { span, .. }
            | Expr::InterpolatedString { span, .. }
            | Expr::Int { span, .. }
            | Expr::Float { span, .. }
            | Expr::Bool { span, .. }
            | Expr::Null { span }
            | Expr::Array { span, .. }
            | Expr::ArrayRepeat { span, .. }
            | Expr::Index { span, .. }
            | Expr::PropertyAccess { span, .. }
            | Expr::MethodCall { span, .. }
            | Expr::IsType { span, .. }
            | Expr::FunctionCall { span, .. }
            | Expr::CallableCall { span, .. }
            | Expr::StaticCall { span, .. }
            | Expr::StaticMember { span, .. }
            | Expr::New { span, .. }
            | Expr::Grouped { span, .. }
            | Expr::Unary { span, .. }
            | Expr::Binary { span, .. }
            | Expr::Range { span, .. }
            | Expr::Match { span, .. }
            | Expr::Unsafe { span, .. } => *span,
            Expr::When(when) => when.span,
            Expr::Closure(closure) => closure.span,
        }
    }
}
