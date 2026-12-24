use crate::collections::{HashMap, HashSet};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::ast::{AttributeTargetKind, AttributeTargetRole};
use crate::build_plan::{GeneratedFor, TargetKind};
use crate::const_eval::ConstValue;
use crate::diagnostics::{Diagnostic, DiagnosticResult};
use crate::names::{GlobalSymbolId, PackageIdentity, SourceIdentity};
use crate::source::Span;
use crate::types::ResolvedType;

pub const ATTRIBUTE_METADATA_SCHEMA_VERSION: u32 = 1;
pub const ATTRIBUTE_METADATA_SCHEMA_VERSION_2: u32 = 2;
pub const ATTRIBUTE_METADATA_SCHEMA_VERSION_3: u32 = 3;
pub const ATTRIBUTE_METADATA_SCHEMA_VERSION_4: u32 = 4;
pub const ATTRIBUTE_PROCESSOR_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AttributeClassIdentity {
    CompilerKnown(String),
    User(GlobalSymbolId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AttributeTarget {
    GlobalDeclaration {
        declaration: GlobalSymbolId,
        kind: AttributeTargetKind,
    },
    ClassMember {
        class: GlobalSymbolId,
        kind: AttributeTargetKind,
        name: String,
        span: Span,
    },
    CallableParameter {
        callable: String,
        parameter_index: usize,
        parameter_name: String,
        roles: Vec<AttributeTargetRole>,
        span: Span,
    },
    EnumCase {
        enumeration: GlobalSymbolId,
        case_index: usize,
        case_name: String,
        span: Span,
    },
    EnumPayloadField {
        enumeration: GlobalSymbolId,
        case_index: usize,
        field_index: usize,
        field_name: String,
        span: Span,
    },
    /// An `extern "C" { ... }` block (Decision 0148 section 18). It declares
    /// no global symbol; its source and position identify it.
    ExternBlock { source: SourceIdentity, span: Span },
}

impl AttributeTarget {
    pub fn canonical_key(&self) -> String {
        match self {
            Self::GlobalDeclaration { declaration, kind } => {
                format!(
                    "global:{}:{}",
                    declaration.qualified_name,
                    kind.protocol_name()
                )
            }
            Self::ClassMember {
                class, kind, name, ..
            } => format!(
                "member:{}:{}:{name}",
                class.qualified_name,
                kind.protocol_name()
            ),
            Self::CallableParameter {
                callable,
                parameter_index,
                roles,
                ..
            } => format!(
                "parameter:{callable}:{parameter_index}:{}",
                roles
                    .iter()
                    .map(|role| role.protocol_name())
                    .collect::<Vec<_>>()
                    .join("+")
            ),
            Self::EnumCase {
                enumeration,
                case_index,
                ..
            } => format!("enum-case:{}:{case_index}", enumeration.qualified_name),
            Self::EnumPayloadField {
                enumeration,
                case_index,
                field_index,
                ..
            } => format!(
                "enum-payload:{}:{case_index}:{field_index}",
                enumeration.qualified_name
            ),
            Self::ExternBlock { source, span } => {
                format!("extern-block:{}:{}", source.0, span.start)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeSchemaParameter {
    pub index: usize,
    pub name: String,
    pub ty: ResolvedType,
    pub has_default: bool,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeClassSchema {
    pub identity: AttributeClassIdentity,
    pub canonical_name: String,
    pub source: Option<SourceIdentity>,
    pub package: PackageIdentity,
    pub declaration_span: Option<Span>,
    pub parameters: Vec<AttributeSchemaParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeAuthoredArgument {
    pub index: usize,
    pub name: Option<String>,
    pub span: Span,
    pub bound_parameter_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeBoundArgument {
    pub parameter_index: usize,
    pub parameter_name: String,
    pub ty: ResolvedType,
    pub value: AttributeValue,
    pub defaulted: bool,
    pub authored_argument_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeApplication {
    pub identity: String,
    pub class_identity: AttributeClassIdentity,
    pub canonical_class_name: String,
    pub target: AttributeTarget,
    pub source: SourceIdentity,
    pub package: PackageIdentity,
    pub group_ordinal: usize,
    pub application_ordinal: usize,
    pub authored_arguments: Vec<AttributeAuthoredArgument>,
    pub bound_arguments: Vec<AttributeBoundArgument>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeValue {
    pub semantic_type: ResolvedType,
    pub value: AttributeValueKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributeValueKind {
    Integer {
        value: String,
    },
    Float {
        value: String,
    },
    String(String),
    Bool(bool),
    Null,
    Enum {
        case: String,
    },
    PayloadEnum {
        case: String,
        fields: Vec<AttributeValue>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttributeSemanticInfo {
    pub schemas: Vec<AttributeClassSchema>,
    pub applications: Vec<AttributeApplication>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributeMetadataDocumentV1 {
    pub schema_version: u32,
    pub edition: String,
    pub compiler_revision: String,
    pub graph_fingerprint: String,
    pub selected_target: MetadataTargetV1,
    pub packages: Vec<MetadataPackageV1>,
    pub sources: Vec<MetadataSourceV1>,
    pub attribute_classes: Vec<MetadataAttributeClassV1>,
    pub applications: Vec<MetadataApplicationV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributeMetadataDocumentV2 {
    pub schema_version: u32,
    pub edition: String,
    pub compiler_revision: String,
    pub graph_fingerprint: String,
    pub selected_target: MetadataTargetV1,
    pub packages: Vec<MetadataPackageV1>,
    pub sources: Vec<MetadataSourceV1>,
    pub attribute_classes: Vec<MetadataAttributeClassV1>,
    pub applications: Vec<MetadataApplicationV1>,
    pub callables: Vec<MetadataCallableV2>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributeMetadataDocumentV3 {
    pub schema_version: u32,
    pub edition: String,
    pub compiler_revision: String,
    pub graph_fingerprint: String,
    pub selected_target: MetadataTargetV1,
    pub packages: Vec<MetadataPackageV1>,
    pub sources: Vec<MetadataSourceV1>,
    pub attribute_classes: Vec<MetadataAttributeClassV1>,
    pub applications: Vec<MetadataApplicationV1>,
    pub callables: Vec<MetadataCallableV2>,
    pub test_suites: Vec<MetadataTestSuiteV3>,
    pub tests: Vec<MetadataTestV3>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributeMetadataDocumentV4 {
    pub schema_version: u32,
    pub edition: String,
    pub compiler_revision: String,
    pub graph_fingerprint: String,
    pub selected_target: MetadataTargetV1,
    pub packages: Vec<MetadataPackageV1>,
    pub sources: Vec<MetadataSourceV1>,
    pub attribute_classes: Vec<MetadataAttributeClassV1>,
    pub applications: Vec<MetadataApplicationV1>,
    pub callables: Vec<MetadataCallableV2>,
    pub test_suites: Vec<MetadataTestSuiteV3>,
    pub tests: Vec<MetadataTestV3>,
    pub unsafe_forms: Vec<MetadataUnsafeFormV4>,
}

/// One unsafe form of an authored source (Decision 0148 section 25).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataUnsafeFormV4 {
    pub kind: crate::unsafe_policy::UnsafeFormKind,
    /// The declared name; an unsafe context has none.
    pub name: Option<String>,
    pub package: String,
    pub source: String,
    /// The word that makes the form unsafe, or an extern declaration's name.
    pub location: MetadataLocationV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataTestSuiteV3 {
    pub identity: String,
    pub display_name: String,
    pub path_segments: Vec<String>,
    pub package: String,
    pub source: String,
    pub parent_suite: Option<String>,
    pub authored_ordinal: usize,
    pub location: MetadataLocationV1,
    pub call_name_location: MetadataLocationV1,
    pub description_location: MetadataLocationV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataTestOriginV3 {
    Attribute,
    Behavioral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataTestSpellingV3 {
    It,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataTestShapeIssueV3 {
    TargetIsNotCallable,
    CallableIsNotAFunction,
    FunctionIsGeneric,
    FunctionHasParameters,
    FunctionDoesNotReturnVoid,
    UnsupportedAccess,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataTestCallableV3 {
    pub identity: String,
    pub canonical_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataTestV3 {
    pub identity: String,
    pub display_name: String,
    pub path_segments: Vec<String>,
    pub origin: MetadataTestOriginV3,
    pub authored_spelling: Option<MetadataTestSpellingV3>,
    pub package: String,
    pub source: String,
    pub suite: Option<String>,
    pub target: String,
    pub callable: Option<MetadataTestCallableV3>,
    pub executable: bool,
    pub shape_issue: Option<MetadataTestShapeIssueV3>,
    pub authored_ordinal: usize,
    pub location: MetadataLocationV1,
    pub call_name_location: MetadataLocationV1,
    pub description_location: MetadataLocationV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataCallableV2 {
    pub identity: String,
    pub canonical_name: String,
    pub kind: String,
    pub package: String,
    pub source: String,
    pub access: String,
    pub generic_parameter_count: usize,
    pub parameters: Vec<MetadataCallableParameterV2>,
    pub return_type: String,
    pub required_effects: Vec<String>,
    pub ambient_effects: Vec<String>,
    pub location: MetadataLocationV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataCallableParameterV2 {
    pub index: usize,
    pub name: String,
    pub r#type: String,
    pub ownership: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataTargetV1 {
    pub package: String,
    pub kind: String,
    pub entry_source: Option<String>,
}

impl MetadataTargetV1 {
    pub fn from_parts(
        package: &PackageIdentity,
        kind: TargetKind,
        entry_source: Option<&SourceIdentity>,
    ) -> Self {
        Self {
            package: package.display_name().to_string(),
            kind: match kind {
                TargetKind::Binary => "binary",
                TargetKind::Library => "library",
            }
            .to_string(),
            entry_source: entry_source.map(|source| public_source_identity(&source.0)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataPackageV1 {
    pub identity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataSourceV1 {
    pub identity: String,
    pub package: String,
    pub display_path: String,
    pub byte_length: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataLocationV1 {
    pub source: String,
    pub display_path: String,
    pub byte_start: usize,
    pub byte_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataAttributeClassV1 {
    pub identity: String,
    pub canonical_name: String,
    pub package: String,
    pub source: Option<String>,
    pub parameters: Vec<MetadataSchemaParameterV1>,
    pub location: Option<MetadataLocationV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataSchemaParameterV1 {
    pub index: usize,
    pub name: String,
    pub r#type: String,
    pub has_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataApplicationV1 {
    pub identity: String,
    pub attribute_class: String,
    pub target: String,
    pub source: String,
    pub package: String,
    pub group_ordinal: usize,
    pub application_ordinal: usize,
    pub authored_arguments: Vec<MetadataAuthoredArgumentV1>,
    pub bound_arguments: Vec<MetadataBoundArgumentV1>,
    pub location: MetadataLocationV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataAuthoredArgumentV1 {
    pub index: usize,
    pub name: Option<String>,
    pub bound_parameter_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataBoundArgumentV1 {
    pub parameter_index: usize,
    pub parameter_name: String,
    pub r#type: String,
    pub value: MetadataValueV1,
    pub defaulted: bool,
    pub authored_argument_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum MetadataValueV1 {
    Integer {
        r#type: String,
        value: String,
    },
    Float {
        r#type: String,
        value: String,
    },
    String {
        r#type: String,
        value: String,
    },
    Bool {
        r#type: String,
        value: bool,
    },
    Null {
        r#type: String,
    },
    Enum {
        r#type: String,
        case: String,
    },
    PayloadEnum {
        r#type: String,
        case: String,
        fields: Vec<MetadataValueV1>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributeProcessorRequestV1 {
    pub schema_version: u32,
    pub edition: String,
    pub compiler_revision: String,
    pub graph_fingerprint: String,
    pub processor_package: String,
    pub selected_target: MetadataTargetV1,
    pub sources: Vec<MetadataSourceV1>,
    pub attribute_classes: Vec<MetadataAttributeClassV1>,
    pub applications: Vec<MetadataApplicationV1>,
}

impl AttributeProcessorRequestV1 {
    pub fn from_metadata(
        document: &AttributeMetadataDocumentV1,
        processor_package: impl Into<String>,
    ) -> DiagnosticResult<Self> {
        let processor_package = processor_package.into();
        validate_processor_package(&processor_package)?;
        Ok(Self {
            schema_version: ATTRIBUTE_PROCESSOR_SCHEMA_VERSION,
            edition: document.edition.clone(),
            compiler_revision: document.compiler_revision.clone(),
            graph_fingerprint: document.graph_fingerprint.clone(),
            processor_package,
            selected_target: document.selected_target.clone(),
            sources: document.sources.clone(),
            attribute_classes: document.attribute_classes.clone(),
            applications: document.applications.clone(),
        })
    }
}

pub fn validate_processor_request(request: &AttributeProcessorRequestV1) -> DiagnosticResult<()> {
    let mut diagnostics = Vec::new();
    if request.schema_version != ATTRIBUTE_PROCESSOR_SCHEMA_VERSION {
        diagnostics.push(protocol_diagnostic(format!(
            "unsupported attribute processor schema version `{}`",
            request.schema_version
        )));
    }
    if request.edition.is_empty()
        || request.compiler_revision.is_empty()
        || request.graph_fingerprint.is_empty()
    {
        diagnostics.push(protocol_diagnostic(
            "attribute processor request provenance fields must not be empty",
        ));
    }
    if let Err(mut package_diagnostics) = validate_processor_package(&request.processor_package) {
        diagnostics.append(&mut package_diagnostics);
    }
    let mut source_identities = HashSet::default();
    for source in &request.sources {
        if source.identity.is_empty()
            || source.package.is_empty()
            || source.display_path.is_empty()
            || !source_identities.insert(source.identity.as_str())
        {
            diagnostics.push(protocol_diagnostic(
                "attribute processor request contains an invalid or duplicate source inventory entry",
            ));
        }
    }
    for application in &request.applications {
        for argument in &application.bound_arguments {
            if argument.r#type != metadata_value_type(&argument.value) {
                diagnostics.push(protocol_diagnostic(format!(
                    "attribute argument `{}` has inconsistent metadata type identities",
                    argument.parameter_name
                )));
                continue;
            }
            if let Err(message) = validate_metadata_value(&argument.value) {
                diagnostics.push(protocol_diagnostic(message));
            }
        }
    }

    if diagnostics.is_empty() {
        Ok(())
    } else {
        Err(diagnostics)
    }
}

pub fn parse_processor_request_json(bytes: &[u8]) -> DiagnosticResult<AttributeProcessorRequestV1> {
    let request =
        serde_json::from_slice::<AttributeProcessorRequestV1>(bytes).map_err(|error| {
            vec![protocol_diagnostic(format!(
                "invalid attribute processor request JSON: {error}"
            ))]
        })?;
    validate_processor_request(&request)?;
    Ok(request)
}

pub fn parse_processor_response_json(
    bytes: &[u8],
    request: &AttributeProcessorRequestV1,
    handwritten_sources: &[String],
) -> DiagnosticResult<AttributeProcessorResponseV1> {
    let response =
        serde_json::from_slice::<AttributeProcessorResponseV1>(bytes).map_err(|error| {
            vec![protocol_diagnostic(format!(
                "invalid attribute processor response JSON: {error}"
            ))]
        })?;
    validate_processor_response(&response, request, handwritten_sources)?;
    Ok(response)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributeProcessorResponseV1 {
    pub schema_version: u32,
    pub graph_fingerprint: String,
    pub diagnostics: Vec<ProcessorDiagnosticV1>,
    pub generated_sources: Vec<GeneratedSourceV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessorDiagnosticV1 {
    pub code: String,
    pub title: String,
    pub severity: ProcessorDiagnosticSeverityV1,
    pub message: String,
    pub labels: Vec<ProcessorDiagnosticLabelV1>,
    pub explanation: Option<String>,
    pub help: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessorDiagnosticSeverityV1 {
    Error,
    Warning,
    Information,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessorDiagnosticLabelV1 {
    pub source: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GeneratedSourceV1 {
    pub relative_path: String,
    pub generated_for: GeneratedForV1,
    pub contents: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GeneratedForV1 {
    Main,
    Development,
}

impl From<GeneratedFor> for GeneratedForV1 {
    fn from(value: GeneratedFor) -> Self {
        match value {
            GeneratedFor::Main => Self::Main,
            GeneratedFor::Development => Self::Development,
        }
    }
}

pub fn validate_processor_response(
    response: &AttributeProcessorResponseV1,
    request: &AttributeProcessorRequestV1,
    handwritten_sources: &[String],
) -> DiagnosticResult<()> {
    let mut diagnostics = Vec::new();
    if response.schema_version != ATTRIBUTE_PROCESSOR_SCHEMA_VERSION {
        diagnostics.push(protocol_diagnostic(format!(
            "unsupported attribute processor schema version `{}`",
            response.schema_version
        )));
    }
    if response.graph_fingerprint != request.graph_fingerprint {
        diagnostics.push(protocol_diagnostic(
            "attribute processor response graph fingerprint does not match the request",
        ));
    }

    let handwritten = handwritten_sources
        .iter()
        .map(|path| path.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let source_lengths = request
        .sources
        .iter()
        .map(|source| (source.identity.as_str(), source.byte_length))
        .collect::<HashMap<_, _>>();
    let mut exact = HashSet::default();
    let mut folded = HashSet::default();
    for source in &response.generated_sources {
        if let Err(message) = validate_generated_path(&source.relative_path) {
            diagnostics.push(protocol_diagnostic(message));
            continue;
        }
        let folded_path = source.relative_path.to_ascii_lowercase();
        if !exact.insert(source.relative_path.clone()) {
            diagnostics.push(protocol_diagnostic(format!(
                "duplicate generated source path `{}`",
                source.relative_path
            )));
        } else if !folded.insert(folded_path.clone()) {
            diagnostics.push(protocol_diagnostic(format!(
                "generated source path `{}` collides by case with another output",
                source.relative_path
            )));
        }
        if handwritten.contains(&folded_path) {
            diagnostics.push(protocol_diagnostic(format!(
                "generated source path `{}` would overwrite handwritten source",
                source.relative_path
            )));
        }
        let actual_hash = crate::runtime_digest::sha256_hex(source.contents.as_bytes());
        if source.content_hash != actual_hash {
            diagnostics.push(protocol_diagnostic(format!(
                "generated source `{}` has an invalid content hash",
                source.relative_path
            )));
        }
    }

    for diagnostic in &response.diagnostics {
        if doria_diagnostic_catalogue::DIAGNOSTIC_CODES.contains(&diagnostic.code.as_str()) {
            diagnostics.push(protocol_diagnostic(format!(
                "processor diagnostic code `{}` is reserved by the compiler",
                diagnostic.code
            )));
        }
        if !is_title_case(&diagnostic.title) {
            diagnostics.push(protocol_diagnostic(format!(
                "processor diagnostic title `{}` is not Title Case",
                diagnostic.title
            )));
        }
        if diagnostic.code.is_empty()
            || diagnostic.message.is_empty()
            || diagnostic
                .labels
                .iter()
                .any(|label| label.source.is_empty() || label.byte_start > label.byte_end)
        {
            diagnostics.push(protocol_diagnostic(format!(
                "processor diagnostic `{}` is missing required structured information",
                diagnostic.code
            )));
        }
        for label in &diagnostic.labels {
            match source_lengths.get(label.source.as_str()) {
                Some(byte_length) if label.byte_end <= *byte_length => {}
                Some(_) => diagnostics.push(protocol_diagnostic(format!(
                    "processor diagnostic `{}` has a label outside source `{}`",
                    diagnostic.code, label.source
                ))),
                None if !label.source.is_empty() => diagnostics.push(protocol_diagnostic(format!(
                    "processor diagnostic `{}` refers to unknown source `{}`",
                    diagnostic.code, label.source
                ))),
                None => {}
            }
        }
        if contains_unsafe_terminal_text(&diagnostic.code)
            || contains_unsafe_terminal_text(&diagnostic.title)
            || contains_unsafe_terminal_text(&diagnostic.message)
            || diagnostic
                .explanation
                .as_deref()
                .is_some_and(contains_unsafe_terminal_text)
            || diagnostic
                .help
                .as_deref()
                .is_some_and(contains_unsafe_terminal_text)
            || diagnostic.labels.iter().any(|label| {
                contains_unsafe_terminal_text(&label.source)
                    || contains_unsafe_terminal_text(&label.message)
            })
        {
            diagnostics.push(protocol_diagnostic(format!(
                "processor diagnostic `{}` contains unsafe terminal control bytes",
                diagnostic.code
            )));
        }
    }

    if diagnostics.is_empty() {
        Ok(())
    } else {
        Err(diagnostics)
    }
}

fn validate_processor_package(value: &str) -> DiagnosticResult<()> {
    let mut parts = value.split('/');
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
    };
    let valid = parts.next().is_some_and(valid_part)
        && parts.next().is_some_and(valid_part)
        && parts.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(vec![protocol_diagnostic(format!(
            "invalid processor package identity `{value}`"
        ))])
    }
}

fn validate_generated_path(value: &str) -> Result<(), String> {
    if value.is_empty() || value.contains('\0') || value.contains("://") || value.contains('\\') {
        return Err(format!("invalid generated source path `{value}`"));
    }
    let path = Path::new(value);
    if path.is_absolute() || value.as_bytes().get(1) == Some(&b':') {
        return Err(format!(
            "generated source path `{value}` must be package-relative"
        ));
    }
    let mut has_component = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_component = true,
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(format!("generated source path `{value}` is not normalized"));
            }
        }
    }
    if !has_component {
        return Err(format!("invalid generated source path `{value}`"));
    }
    let normalized = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    if normalized != value {
        return Err(format!("generated source path `{value}` is not normalized"));
    }
    if path.extension().and_then(|extension| extension.to_str()) != Some("doria") {
        return Err(format!(
            "generated source path `{value}` must name a `.doria` source file"
        ));
    }
    Ok(())
}

fn metadata_value_type(value: &MetadataValueV1) -> &str {
    match value {
        MetadataValueV1::Integer { r#type, .. }
        | MetadataValueV1::Float { r#type, .. }
        | MetadataValueV1::String { r#type, .. }
        | MetadataValueV1::Bool { r#type, .. }
        | MetadataValueV1::Null { r#type }
        | MetadataValueV1::Enum { r#type, .. }
        | MetadataValueV1::PayloadEnum { r#type, .. } => r#type,
    }
}

fn validate_metadata_value(value: &MetadataValueV1) -> Result<(), String> {
    let ty = metadata_value_type(value);
    let base = ty.strip_prefix('?').unwrap_or(ty);
    match value {
        MetadataValueV1::Integer { value, .. } => {
            let Some(integer_type) = crate::numeric::IntegerType::from_source_name(base) else {
                return Err(format!("metadata integer uses non-integer type `{ty}`"));
            };
            let (negative, magnitude) = value
                .strip_prefix('-')
                .map_or((false, value.as_str()), |magnitude| (true, magnitude));
            let magnitude = crate::numeric::parse_decimal_magnitude(magnitude)
                .ok_or_else(|| format!("metadata integer `{value}` is malformed or oversized"))?;
            let parsed =
                crate::numeric::IntegerValue::from_literal(integer_type, magnitude, negative)
                    .ok_or_else(|| format!("metadata integer `{value}` is outside `{ty}` range"))?;
            if parsed.display() != *value {
                return Err(format!("metadata integer `{value}` is not canonical"));
            }
        }
        MetadataValueV1::Float { value, .. } => {
            let Some(float_type) = crate::numeric::FloatType::from_source_name(base) else {
                return Err(format!("metadata float uses non-float type `{ty}`"));
            };
            let parsed = match value.as_str() {
                "NaN" => crate::numeric::FloatValue::from_f64(f64::NAN),
                "Infinity" => crate::numeric::FloatValue::from_f64(f64::INFINITY),
                "-Infinity" => crate::numeric::FloatValue::from_f64(f64::NEG_INFINITY),
                _ => crate::numeric::FloatValue::parse_decimal(float_type, value)
                    .ok_or_else(|| format!("metadata float `{value}` is malformed"))?,
            };
            let parsed = match float_type {
                crate::numeric::FloatType::Float32 => {
                    crate::numeric::FloatValue::from_f32(parsed.as_f64() as f32)
                }
                crate::numeric::FloatType::Float64 => parsed,
            };
            if parsed.display() != *value {
                return Err(format!("metadata float `{value}` is not canonical"));
            }
        }
        MetadataValueV1::String { .. } if base != "string" => {
            return Err(format!("metadata string uses non-string type `{ty}`"));
        }
        MetadataValueV1::Bool { .. } if base != "bool" => {
            return Err(format!("metadata boolean uses non-bool type `{ty}`"));
        }
        MetadataValueV1::Null { .. } if !ty.starts_with('?') => {
            return Err(format!(
                "metadata null requires a nullable type, found `{ty}`"
            ));
        }
        MetadataValueV1::Enum { case, .. } | MetadataValueV1::PayloadEnum { case, .. }
            if base.is_empty() || case.is_empty() =>
        {
            return Err("metadata enum identity and case must not be empty".to_string());
        }
        MetadataValueV1::PayloadEnum { fields, .. } => {
            for field in fields {
                validate_metadata_value(field)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn protocol_diagnostic(message: impl Into<String>) -> Diagnostic {
    Diagnostic::new("E0699", message, Span::default())
        .with_title("Invalid Attribute Processor Protocol")
}

fn is_title_case(value: &str) -> bool {
    value.split_whitespace().all(|word| {
        !word.chars().any(char::is_alphabetic)
            || word.chars().next().is_some_and(char::is_uppercase)
    })
}

fn contains_unsafe_terminal_text(value: &str) -> bool {
    value
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
}

pub fn metadata_type_name(ty: &ResolvedType) -> String {
    match ty {
        ResolvedType::Void => "void".to_string(),
        ResolvedType::Integer(ty) => ty.source_name().to_string(),
        ResolvedType::Float(ty) => ty.source_name().to_string(),
        ResolvedType::String => "string".to_string(),
        ResolvedType::Bool => "bool".to_string(),
        ResolvedType::Null => "null".to_string(),
        ResolvedType::Enum(ty) => ty.name.clone(),
        ResolvedType::Nullable(inner) => format!("?{}", metadata_type_name(inner)),
        ResolvedType::Bytes => "Bytes".to_string(),
        ResolvedType::ByteRegion(kind) => kind.source_name().to_string(),
        ResolvedType::ArrayRegion(kind, element) => {
            format!(
                "{}<{}>",
                kind.array_source_name(),
                metadata_type_name(element)
            )
        }
        ResolvedType::Mixed => "mixed".to_string(),
        ResolvedType::Error => "Error".to_string(),
        ResolvedType::TypeParameter(name) => {
            crate::trait_composition::authored_type_parameter_name(name).to_owned()
        }
        ResolvedType::Function(function) => {
            let invocation = match function.invocation_mode {
                crate::types::FunctionInvocationMode::Readonly => "",
                crate::types::FunctionInvocationMode::Writable => " writable",
                crate::types::FunctionInvocationMode::Once => " once",
            };
            let parameters = function
                .parameters
                .iter()
                .map(|parameter| {
                    let ownership = match parameter.ownership_mode {
                        crate::types::FunctionTypeParameterMode::Readonly => "",
                        crate::types::FunctionTypeParameterMode::Writable => "writable ",
                        crate::types::FunctionTypeParameterMode::Take => "take ",
                    };
                    format!("{ownership}{}", metadata_type_name(&parameter.ty))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut display = format!(
                "function{invocation}({parameters}): {}",
                metadata_type_name(&function.return_type)
            );
            if !function.checked_effects.is_empty() {
                display.push_str(" throws ");
                display.push_str(
                    &function
                        .checked_effects
                        .iter()
                        .map(metadata_type_name)
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            display
        }
        ResolvedType::InterfaceSelf(_) | ResolvedType::TraitSelf(_) => "self".to_string(),
        ResolvedType::Class(class) | ResolvedType::Interface(class)
            if class.arguments.is_empty() =>
        {
            class.name.clone()
        }
        ResolvedType::Class(class) | ResolvedType::Interface(class) => format!(
            "{}<{}>",
            class.name,
            class
                .arguments
                .iter()
                .map(metadata_type_name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ResolvedType::TypedArray(inner) => format!("{}[]", metadata_type_name(inner)),
        ResolvedType::List(inner) => format!("List<{}>", metadata_type_name(inner)),
        ResolvedType::Dictionary(key, value) => format!(
            "Dictionary<{}, {}>",
            metadata_type_name(key),
            metadata_type_name(value)
        ),
        ResolvedType::SortedDictionary(key, value) => format!(
            "SortedDictionary<{}, {}>",
            metadata_type_name(key),
            metadata_type_name(value)
        ),
        ResolvedType::Set(inner) => format!("Set<{}>", metadata_type_name(inner)),
        ResolvedType::SortedSet(inner) => format!("SortedSet<{}>", metadata_type_name(inner)),
        ResolvedType::PriorityQueue(inner) => {
            format!("PriorityQueue<{}>", metadata_type_name(inner))
        }
        ResolvedType::Deque(inner) => format!("Deque<{}>", metadata_type_name(inner)),
        ResolvedType::SharedHandle(kind, inner) => {
            format!("{}<{}>", kind.source_name(), metadata_type_name(inner))
        }
        ResolvedType::Foreign(foreign) => foreign.display_with(metadata_type_name),
        ResolvedType::Unsupported => "Unknown".to_string(),
    }
}

pub fn attribute_value_from_const(
    semantic_type: ResolvedType,
    value: ConstValue,
    evaluation: &crate::const_eval::Evaluation,
) -> Option<AttributeValue> {
    let value = match value {
        ConstValue::Integer(value) => AttributeValueKind::Integer {
            value: value.display(),
        },
        ConstValue::Float(value) => AttributeValueKind::Float {
            value: value.display(),
        },
        ConstValue::String(value) => AttributeValueKind::String(value),
        ConstValue::Bool(value) => AttributeValueKind::Bool(value),
        ConstValue::Null => AttributeValueKind::Null,
        ConstValue::Enum(value) => {
            let (_, case) = evaluation.enum_case_name(&value)?;
            AttributeValueKind::Enum {
                case: case.to_string(),
            }
        }
        ConstValue::PayloadEnum(value) => {
            let (_, case) = evaluation.payload_case_name(&value.value)?;
            let fields = value
                .fields
                .into_iter()
                .zip(value.field_types)
                .map(|(field, ty)| attribute_value_from_const(ty, field, evaluation))
                .collect::<Option<Vec<_>>>()?;
            AttributeValueKind::PayloadEnum {
                case: case.to_string(),
                fields,
            }
        }
        // Attribute schemas admit no foreign struct or union type.
        ConstValue::ForeignAggregate(_) => return None,
    };
    Some(AttributeValue {
        semantic_type,
        value,
    })
}

impl AttributeValue {
    pub fn to_metadata_value(&self) -> MetadataValueV1 {
        let ty = metadata_type_name(&self.semantic_type);
        match &self.value {
            AttributeValueKind::Integer { value } => MetadataValueV1::Integer {
                r#type: ty,
                value: value.clone(),
            },
            AttributeValueKind::Float { value } => MetadataValueV1::Float {
                r#type: ty,
                value: value.clone(),
            },
            AttributeValueKind::String(value) => MetadataValueV1::String {
                r#type: ty,
                value: value.clone(),
            },
            AttributeValueKind::Bool(value) => MetadataValueV1::Bool {
                r#type: ty,
                value: *value,
            },
            AttributeValueKind::Null => MetadataValueV1::Null { r#type: ty },
            AttributeValueKind::Enum { case } => MetadataValueV1::Enum {
                r#type: ty,
                case: case.clone(),
            },
            AttributeValueKind::PayloadEnum { case, fields } => MetadataValueV1::PayloadEnum {
                r#type: ty,
                case: case.clone(),
                fields: fields.iter().map(Self::to_metadata_value).collect(),
            },
        }
    }
}

pub fn metadata_document(
    hir: &crate::hir::Program,
    graph_fingerprint: impl Into<String>,
) -> AttributeMetadataDocumentV1 {
    let mut sources = hir
        .sources
        .iter()
        .map(|source| MetadataSourceV1 {
            identity: public_source_identity(&source.identity.0),
            package: source.package.display_name().to_string(),
            display_path: public_display_path(&source.display_path),
            byte_length: source.source.text.len(),
        })
        .collect::<Vec<_>>();
    sources.sort_by(|left, right| {
        (left.package.as_str(), left.identity.as_str())
            .cmp(&(right.package.as_str(), right.identity.as_str()))
    });
    let mut packages = hir
        .packages
        .iter()
        .map(|package| MetadataPackageV1 {
            identity: package.identity.display_name().to_string(),
        })
        .collect::<Vec<_>>();
    packages.sort_by(|left, right| left.identity.cmp(&right.identity));

    let location_for = |span: Span, source_identity: Option<&SourceIdentity>| {
        let source = hir.sources.iter().find(|source| source.id == span.source);
        let identity = source
            .map(|source| public_source_identity(&source.identity.0))
            .or_else(|| source_identity.map(|source| public_source_identity(&source.0)))
            .unwrap_or_else(|| "<unknown>".to_string());
        let display_path = source
            .map(|source| public_display_path(&source.display_path))
            .unwrap_or_else(|| identity.clone());
        MetadataLocationV1 {
            source: identity,
            display_path,
            byte_start: span.start,
            byte_end: span.end,
        }
    };

    let mut attribute_classes = hir
        .attribute_metadata
        .schemas
        .iter()
        .map(|schema| MetadataAttributeClassV1 {
            identity: attribute_class_identity(&schema.identity),
            canonical_name: schema.canonical_name.clone(),
            package: schema.package.display_name().to_string(),
            source: schema
                .source
                .as_ref()
                .map(|source| public_source_identity(&source.0)),
            parameters: schema
                .parameters
                .iter()
                .map(|parameter| MetadataSchemaParameterV1 {
                    index: parameter.index,
                    name: parameter.name.clone(),
                    r#type: metadata_type_name(&parameter.ty),
                    has_default: parameter.has_default,
                })
                .collect(),
            location: schema
                .declaration_span
                .map(|span| location_for(span, schema.source.as_ref())),
        })
        .collect::<Vec<_>>();
    attribute_classes.sort_by(|left, right| left.identity.cmp(&right.identity));

    let mut applications = hir
        .attribute_metadata
        .applications
        .iter()
        .map(|application| MetadataApplicationV1 {
            identity: format!(
                "{}#{}:{}:{}",
                public_source_identity(&application.source.0),
                application.target.canonical_key(),
                application.group_ordinal,
                application.application_ordinal
            ),
            attribute_class: attribute_class_identity(&application.class_identity),
            target: application.target.canonical_key(),
            source: public_source_identity(&application.source.0),
            package: application.package.display_name().to_string(),
            group_ordinal: application.group_ordinal,
            application_ordinal: application.application_ordinal,
            authored_arguments: application
                .authored_arguments
                .iter()
                .map(|argument| MetadataAuthoredArgumentV1 {
                    index: argument.index,
                    name: argument.name.clone(),
                    bound_parameter_index: argument.bound_parameter_index,
                })
                .collect(),
            bound_arguments: application
                .bound_arguments
                .iter()
                .map(|argument| MetadataBoundArgumentV1 {
                    parameter_index: argument.parameter_index,
                    parameter_name: argument.parameter_name.clone(),
                    r#type: metadata_type_name(&argument.ty),
                    value: argument.value.to_metadata_value(),
                    defaulted: argument.defaulted,
                    authored_argument_index: argument.authored_argument_index,
                })
                .collect(),
            location: location_for(application.span, Some(&application.source)),
        })
        .collect::<Vec<_>>();
    applications.sort_by(|left, right| {
        (
            left.package.as_str(),
            left.source.as_str(),
            left.location.byte_start,
            left.group_ordinal,
            left.application_ordinal,
        )
            .cmp(&(
                right.package.as_str(),
                right.source.as_str(),
                right.location.byte_start,
                right.group_ordinal,
                right.application_ordinal,
            ))
    });

    AttributeMetadataDocumentV1 {
        schema_version: ATTRIBUTE_METADATA_SCHEMA_VERSION,
        edition: hir
            .semantic_info
            .compilation_context
            .edition
            .source_name()
            .to_string(),
        compiler_revision: crate::BUILD_COMMIT.to_string(),
        graph_fingerprint: graph_fingerprint.into(),
        selected_target: MetadataTargetV1::from_parts(
            &hir.selected_target.package,
            hir.selected_target.kind,
            hir.selected_target.entry_source.as_ref(),
        ),
        packages,
        sources,
        attribute_classes,
        applications,
    }
}

pub fn metadata_document_v2(
    hir: &crate::hir::Program,
    graph_fingerprint: impl Into<String>,
) -> AttributeMetadataDocumentV2 {
    let base = metadata_document(hir, graph_fingerprint);
    let mut callables = Vec::new();
    for item in &hir.items {
        match item {
            crate::hir::Item::Function(function) => {
                callables.push(metadata_callable_v2(hir, function, None));
            }
            crate::hir::Item::Class(class) => {
                for member in &class.members {
                    if let crate::hir::ClassMember::Method(method) = member {
                        callables.push(metadata_callable_v2(hir, method, Some(class)));
                    }
                }
            }
            crate::hir::Item::Enum(_)
            | crate::hir::Item::Constant(_)
            | crate::hir::Item::Statement(_) => {}
        }
    }
    callables.sort_by(|left, right| {
        (
            left.package.as_str(),
            left.canonical_name.as_str(),
            left.kind.as_str(),
            left.source.as_str(),
            left.location.byte_start,
        )
            .cmp(&(
                right.package.as_str(),
                right.canonical_name.as_str(),
                right.kind.as_str(),
                right.source.as_str(),
                right.location.byte_start,
            ))
    });
    AttributeMetadataDocumentV2 {
        schema_version: ATTRIBUTE_METADATA_SCHEMA_VERSION_2,
        edition: base.edition,
        compiler_revision: base.compiler_revision,
        graph_fingerprint: base.graph_fingerprint,
        selected_target: base.selected_target,
        packages: base.packages,
        sources: base.sources,
        attribute_classes: base.attribute_classes,
        applications: base.applications,
        callables,
    }
}

pub fn metadata_document_v3(
    hir: &crate::hir::Program,
    graph_fingerprint: impl Into<String>,
) -> AttributeMetadataDocumentV3 {
    let base = metadata_document_v2(hir, graph_fingerprint);
    let location_for = |span: Span, source_identity: &SourceIdentity| {
        let source = hir.sources.iter().find(|source| source.id == span.source);
        let identity = source
            .map(|source| public_source_identity(&source.identity.0))
            .unwrap_or_else(|| public_source_identity(&source_identity.0));
        MetadataLocationV1 {
            source: identity.clone(),
            display_path: source
                .map(|source| public_display_path(&source.display_path))
                .unwrap_or(identity),
            byte_start: span.start,
            byte_end: span.end,
        }
    };
    let mut test_suites = hir
        .test_suites
        .iter()
        .map(|suite| MetadataTestSuiteV3 {
            identity: suite.identity.clone(),
            display_name: suite.display_name.clone(),
            path_segments: suite.path_segments.clone(),
            package: suite.package.display_name().to_string(),
            source: public_source_identity(&suite.source.0),
            parent_suite: suite.parent_suite.clone(),
            authored_ordinal: suite.authored_ordinal,
            location: location_for(suite.declaration_span, &suite.source),
            call_name_location: location_for(suite.call_name_span, &suite.source),
            description_location: location_for(suite.description_span, &suite.source),
        })
        .collect::<Vec<_>>();
    test_suites.sort_by(|left, right| {
        (
            left.package.as_str(),
            left.source.as_str(),
            left.location.byte_start,
            left.authored_ordinal,
        )
            .cmp(&(
                right.package.as_str(),
                right.source.as_str(),
                right.location.byte_start,
                right.authored_ordinal,
            ))
    });
    let mut tests = hir
        .tests
        .iter()
        .map(|test| MetadataTestV3 {
            identity: test.identity.clone(),
            display_name: test.display_name.clone(),
            path_segments: test.path_segments.clone(),
            origin: match test.origin {
                crate::testing::TestOrigin::Attribute => MetadataTestOriginV3::Attribute,
                crate::testing::TestOrigin::Behavioral => MetadataTestOriginV3::Behavioral,
            },
            authored_spelling: test.authored_spelling.map(|spelling| match spelling {
                crate::testing::BehavioralTestSpelling::It => MetadataTestSpellingV3::It,
                crate::testing::BehavioralTestSpelling::Test => MetadataTestSpellingV3::Test,
            }),
            package: test.package.display_name().to_string(),
            source: public_source_identity(&test.source.0),
            suite: test.suite.clone(),
            target: test.target.clone(),
            callable: test
                .callable_identity
                .as_ref()
                .zip(test.callable_canonical_name.as_ref())
                .map(|(identity, canonical_name)| MetadataTestCallableV3 {
                    identity: identity.clone(),
                    canonical_name: canonical_name.clone(),
                }),
            executable: test.executable,
            shape_issue: test.shape_issue.map(|issue| match issue {
                crate::testing::TestShapeIssue::TargetIsNotCallable => {
                    MetadataTestShapeIssueV3::TargetIsNotCallable
                }
                crate::testing::TestShapeIssue::CallableIsNotAFunction => {
                    MetadataTestShapeIssueV3::CallableIsNotAFunction
                }
                crate::testing::TestShapeIssue::FunctionIsGeneric => {
                    MetadataTestShapeIssueV3::FunctionIsGeneric
                }
                crate::testing::TestShapeIssue::FunctionHasParameters => {
                    MetadataTestShapeIssueV3::FunctionHasParameters
                }
                crate::testing::TestShapeIssue::FunctionDoesNotReturnVoid => {
                    MetadataTestShapeIssueV3::FunctionDoesNotReturnVoid
                }
                crate::testing::TestShapeIssue::UnsupportedAccess => {
                    MetadataTestShapeIssueV3::UnsupportedAccess
                }
            }),
            authored_ordinal: test.authored_ordinal,
            location: location_for(test.declaration_span, &test.source),
            call_name_location: location_for(test.call_name_span, &test.source),
            description_location: location_for(test.description_span, &test.source),
        })
        .collect::<Vec<_>>();
    tests.sort_by(|left, right| {
        (
            left.package.as_str(),
            left.source.as_str(),
            left.location.byte_start,
            left.authored_ordinal,
        )
            .cmp(&(
                right.package.as_str(),
                right.source.as_str(),
                right.location.byte_start,
                right.authored_ordinal,
            ))
    });
    AttributeMetadataDocumentV3 {
        schema_version: ATTRIBUTE_METADATA_SCHEMA_VERSION_3,
        edition: base.edition,
        compiler_revision: base.compiler_revision,
        graph_fingerprint: base.graph_fingerprint,
        selected_target: base.selected_target,
        packages: base.packages,
        sources: base.sources,
        attribute_classes: base.attribute_classes,
        applications: base.applications,
        callables: base.callables,
        test_suites,
        tests,
    }
}

/// Schema version 4: version 3 with every unsafe form of the `authored`
/// sources of `hir`.
pub fn metadata_document_v4<'a>(
    hir: &crate::hir::Program,
    graph_fingerprint: impl Into<String>,
    authored: impl IntoIterator<Item = &'a crate::ast::Program>,
) -> AttributeMetadataDocumentV4 {
    let base = metadata_document_v3(hir, graph_fingerprint);
    let mut unsafe_forms = authored
        .into_iter()
        .flat_map(crate::unsafe_policy::inventory)
        .filter(|form| form.kind.audited())
        .filter_map(|form| {
            let span = form.keyword_span;
            let source = hir.sources.iter().find(|source| source.id == span.source)?;
            let identity = public_source_identity(&source.identity.0);
            Some(MetadataUnsafeFormV4 {
                kind: form.kind,
                name: form.name,
                package: source.package.display_name().to_string(),
                source: identity.clone(),
                location: MetadataLocationV1 {
                    source: identity,
                    display_path: public_display_path(&source.display_path),
                    byte_start: span.start,
                    byte_end: span.end,
                },
            })
        })
        .collect::<Vec<_>>();
    unsafe_forms.sort_by(|left, right| {
        (
            &left.package,
            &left.source,
            left.location.byte_start,
            left.kind,
        )
            .cmp(&(
                &right.package,
                &right.source,
                right.location.byte_start,
                right.kind,
            ))
    });
    AttributeMetadataDocumentV4 {
        schema_version: ATTRIBUTE_METADATA_SCHEMA_VERSION_4,
        edition: base.edition,
        compiler_revision: base.compiler_revision,
        graph_fingerprint: base.graph_fingerprint,
        selected_target: base.selected_target,
        packages: base.packages,
        sources: base.sources,
        attribute_classes: base.attribute_classes,
        applications: base.applications,
        callables: base.callables,
        test_suites: base.test_suites,
        tests: base.tests,
        unsafe_forms,
    }
}

fn metadata_callable_v2(
    hir: &crate::hir::Program,
    function: &crate::hir::FunctionDecl,
    class: Option<&crate::hir::ClassDecl>,
) -> MetadataCallableV2 {
    let signature = hir
        .semantic_info
        .callable_signatures
        .get(&function.span)
        .expect("checked HIR callables have resolved signatures");
    let owner_name = class.map(|class| {
        class.global_id.as_ref().map_or_else(
            || class.name.clone(),
            |identity| identity.qualified_name.clone(),
        )
    });
    let canonical_name = owner_name.as_ref().map_or_else(
        || {
            function.global_id.as_ref().map_or_else(
                || function.name.clone(),
                |identity| identity.qualified_name.clone(),
            )
        },
        |owner| format!("{owner}::{}", function.name),
    );
    let source = hir
        .sources
        .iter()
        .find(|source| source.identity == function.source_identity);
    let source_identity = public_source_identity(&function.source_identity.0);
    let kind = match (class.is_some(), function.name.as_str()) {
        (true, "__construct") => "constructor",
        (true, "__destruct") => "destructor",
        (true, _) => "method",
        (false, _) => "function",
    };
    let identity = if let Some(class) = class {
        let class_name = class.global_id.as_ref().map_or_else(
            || class.name.clone(),
            |identity| identity.qualified_name.clone(),
        );
        format!("member:{class_name}:{kind}:{}", function.name)
    } else {
        format!("global:{canonical_name}:function")
    };
    MetadataCallableV2 {
        identity,
        canonical_name,
        kind: kind.to_string(),
        package: function.package.display_name().to_string(),
        source: source_identity.clone(),
        access: match function.access {
            crate::ast::MemberAccess::External => "external",
            crate::ast::MemberAccess::Internal => "internal",
        }
        .to_string(),
        generic_parameter_count: signature.generic_parameter_count,
        parameters: signature
            .parameters
            .iter()
            .enumerate()
            .map(|(index, parameter)| MetadataCallableParameterV2 {
                index,
                name: parameter.name.clone(),
                r#type: metadata_type_name(&parameter.r#type),
                ownership: if parameter.take {
                    "take"
                } else if parameter.writable {
                    "writable"
                } else {
                    "readonly"
                }
                .to_string(),
            })
            .collect(),
        return_type: if matches!(kind, "constructor" | "destructor") {
            "void".to_string()
        } else {
            metadata_type_name(&signature.return_type)
        },
        required_effects: function
            .required_checked_effects
            .iter()
            .map(metadata_type_name)
            .collect(),
        ambient_effects: function
            .ambient_checked_effects
            .iter()
            .map(metadata_type_name)
            .collect(),
        location: MetadataLocationV1 {
            source: source_identity.clone(),
            display_path: source
                .map(|source| public_display_path(&source.display_path))
                .unwrap_or(source_identity),
            byte_start: function.span.start,
            byte_end: function.span.end,
        },
    }
}

fn attribute_class_identity(identity: &AttributeClassIdentity) -> String {
    match identity {
        AttributeClassIdentity::CompilerKnown(name) => format!("compiler-known:{name}"),
        AttributeClassIdentity::User(id) => id.qualified_name.clone(),
    }
}

fn public_source_identity(identity: &str) -> String {
    if Path::new(identity).is_absolute() {
        Path::new(identity)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("source.doria")
            .to_string()
    } else {
        identity.to_string()
    }
}

fn public_display_path(path: &str) -> String {
    if Path::new(path).is_absolute() {
        Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("source.doria")
            .to_string()
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn processor_request(sources: Vec<MetadataSourceV1>) -> AttributeProcessorRequestV1 {
        AttributeProcessorRequestV1 {
            schema_version: ATTRIBUTE_PROCESSOR_SCHEMA_VERSION,
            edition: "2026".to_string(),
            compiler_revision: "revision".to_string(),
            graph_fingerprint: "graph".to_string(),
            processor_package: "acme/routes".to_string(),
            selected_target: MetadataTargetV1 {
                package: "acme/application".to_string(),
                kind: "binary".to_string(),
                entry_source: None,
            },
            sources,
            attribute_classes: Vec::new(),
            applications: Vec::new(),
        }
    }

    fn processor_source(identity: &str, byte_length: usize) -> MetadataSourceV1 {
        MetadataSourceV1 {
            identity: identity.to_string(),
            package: "acme/application".to_string(),
            display_path: "main.doria".to_string(),
            byte_length,
        }
    }

    #[test]
    fn processor_response_rejects_unsafe_and_colliding_outputs() {
        let contents = "function generated(): void {}".to_string();
        let hash = crate::runtime_digest::sha256_hex(contents.as_bytes());
        let response = AttributeProcessorResponseV1 {
            schema_version: 1,
            graph_fingerprint: "graph".to_string(),
            diagnostics: Vec::new(),
            generated_sources: vec![
                GeneratedSourceV1 {
                    relative_path: "generated/Main.doria".to_string(),
                    generated_for: GeneratedForV1::Main,
                    contents: contents.clone(),
                    content_hash: hash.clone(),
                },
                GeneratedSourceV1 {
                    relative_path: "generated/main.doria".to_string(),
                    generated_for: GeneratedForV1::Main,
                    contents,
                    content_hash: hash,
                },
                GeneratedSourceV1 {
                    relative_path: "../escape.doria".to_string(),
                    generated_for: GeneratedForV1::Main,
                    contents: String::new(),
                    content_hash: crate::runtime_digest::sha256_hex(b""),
                },
            ],
        };
        let diagnostics =
            validate_processor_response(&response, &processor_request(Vec::new()), &[])
                .unwrap_err();
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("collides by case")));
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("not normalized")));
    }

    #[test]
    fn protocol_deserialization_rejects_unknown_fields() {
        let json = r#"{
            "schemaVersion": 1,
            "graphFingerprint": "graph",
            "diagnostics": [],
            "generatedSources": [],
            "unexpected": true
        }"#;
        assert!(serde_json::from_str::<AttributeProcessorResponseV1>(json).is_err());
    }

    #[test]
    fn processor_request_parser_enforces_version_package_and_typed_values() {
        let valid = r#"{
            "schemaVersion": 1,
            "edition": "2026",
            "compilerRevision": "revision",
            "graphFingerprint": "graph",
            "processorPackage": "acme/routes",
            "selectedTarget": {
                "package": "acme/application",
                "kind": "binary",
                "entrySource": "acme/application:main.doria"
            },
            "sources": [],
            "attributeClasses": [],
            "applications": []
        }"#;
        let request = parse_processor_request_json(valid.as_bytes()).expect("valid request");
        assert_eq!(request.processor_package, "acme/routes");

        let future = valid.replace("\"schemaVersion\": 1", "\"schemaVersion\": 2");
        assert!(parse_processor_request_json(future.as_bytes()).is_err());
        let invalid_package = valid.replace("acme/routes", "Acme Routes");
        assert!(parse_processor_request_json(invalid_package.as_bytes()).is_err());
        assert!(parse_processor_request_json(&[0xff, 0xfe]).is_err());
    }

    #[test]
    fn processor_response_parser_rejects_cross_platform_paths_and_unsafe_diagnostics() {
        let response = r#"{
            "schemaVersion": 1,
            "graphFingerprint": "graph",
            "diagnostics": [{
                "code": "ROUTE001",
                "title": "Invalid Route",
                "severity": "error",
                "message": "unsafe\u001b[31m",
                "labels": [{
                    "source": "acme/application:main.doria",
                    "byteStart": 10,
                    "byteEnd": 5,
                    "message": "route"
                }],
                "explanation": null,
                "help": null
            }],
            "generatedSources": [{
                "relativePath": "..\\escape.doria",
                "generatedFor": "main",
                "contents": "",
                "contentHash": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            }]
        }"#;
        let request = processor_request(vec![processor_source("acme/application:main.doria", 20)]);
        let diagnostics = parse_processor_response_json(response.as_bytes(), &request, &[])
            .expect_err("unsafe response must be rejected");
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("generated source path")));
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unsafe terminal control bytes")));
        assert!(diagnostics.iter().any(|diagnostic| diagnostic
            .message
            .contains("missing required structured information")));
    }

    #[test]
    fn processor_response_accepts_only_doria_source_outputs() {
        let response = AttributeProcessorResponseV1 {
            schema_version: ATTRIBUTE_PROCESSOR_SCHEMA_VERSION,
            graph_fingerprint: "graph".to_string(),
            diagnostics: Vec::new(),
            generated_sources: ["Baton.toml", "Cargo.toml", "generated/program.bin"]
                .into_iter()
                .map(|relative_path| GeneratedSourceV1 {
                    relative_path: relative_path.to_string(),
                    generated_for: GeneratedForV1::Main,
                    contents: String::new(),
                    content_hash: crate::runtime_digest::sha256_hex(b""),
                })
                .collect(),
        };

        let diagnostics =
            validate_processor_response(&response, &processor_request(Vec::new()), &[])
                .expect_err("non-source processor outputs must be rejected");
        assert_eq!(
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.message.contains("`.doria` source file"))
                .count(),
            3
        );
    }

    #[test]
    fn processor_diagnostic_labels_are_bounded_by_the_request_source_inventory() {
        let response = AttributeProcessorResponseV1 {
            schema_version: ATTRIBUTE_PROCESSOR_SCHEMA_VERSION,
            graph_fingerprint: "graph".to_string(),
            diagnostics: vec![ProcessorDiagnosticV1 {
                code: "ROUTE001".to_string(),
                title: "Invalid Route".to_string(),
                severity: ProcessorDiagnosticSeverityV1::Error,
                message: "invalid route".to_string(),
                labels: vec![
                    ProcessorDiagnosticLabelV1 {
                        source: "made-up.doria".to_string(),
                        byte_start: 0,
                        byte_end: 1,
                        message: "unknown source".to_string(),
                    },
                    ProcessorDiagnosticLabelV1 {
                        source: "acme/application:main.doria".to_string(),
                        byte_start: 5,
                        byte_end: 11,
                        message: "outside source".to_string(),
                    },
                ],
                explanation: None,
                help: None,
            }],
            generated_sources: Vec::new(),
        };
        let request = processor_request(vec![processor_source("acme/application:main.doria", 10)]);

        let diagnostics = validate_processor_response(&response, &request, &[])
            .expect_err("invented and out-of-bounds labels must be rejected");
        assert!(diagnostics.iter().any(|diagnostic| diagnostic
            .message
            .contains("unknown source `made-up.doria`")));
        assert!(diagnostics.iter().any(|diagnostic| diagnostic
            .message
            .contains("label outside source `acme/application:main.doria`")));
    }
}
