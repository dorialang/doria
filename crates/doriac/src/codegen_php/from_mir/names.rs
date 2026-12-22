//! PHP symbols named from MIR identities.
//!
//! The PHP backend owns PHP naming: MIR records what each declaration is
//! (a class with its type arguments, a function with its own type
//! arguments, an interface with the declaration it specializes) and this
//! module spells those identities as PHP symbols. A declaration without
//! type arguments keeps the symbol the shared PHP runtime and the rest of
//! the PHP backend give it; a specialization's symbol spells its full
//! identity, so two specializations never share one.

use super::super::{hex_bytes, interface, php_function_name, php_type_symbol};
use super::{malformed, views, Emit};
use crate::class_layout::ClassId;
use crate::collections::HashSet;
use crate::enums::EnumId;
use crate::inline_value::InlineValueType;
use crate::mir::{self, FunctionId, InterfaceTypeId, ScalarType, Type};
use crate::numeric::FloatType;

pub(in crate::codegen_php) struct Names<'a> {
    program: &'a mir::Program,
    /// Methods whose covariant return PHP represents differently from
    /// their virtual family's: PHP declares them under an exact name, and
    /// their return adapter under the family's.
    adapted: HashSet<FunctionId>,
    /// Interface methods PHP dispatches through a view method, because a
    /// class's method of the same name represents a parameter or the result
    /// differently from the interface.
    viewed: HashSet<(InterfaceTypeId, usize)>,
}

impl<'a> Names<'a> {
    pub(super) fn new(program: &'a mir::Program) -> Emit<Self> {
        let mut names = Self {
            program,
            adapted: views::adapted_methods(program),
            viewed: HashSet::default(),
        };
        names.viewed = views::viewed_methods(&names)?;
        Ok(names)
    }

    pub(super) fn program(&self) -> &'a mir::Program {
        self.program
    }

    /// Whether PHP declares `id` under an exact name, its return adapter
    /// taking the virtual family's.
    pub(super) fn adapted(&self, id: FunctionId) -> bool {
        self.adapted.contains(&id)
    }

    /// Whether PHP dispatches an interface method through a view method.
    pub(super) fn viewed(&self, id: InterfaceTypeId, slot: usize) -> bool {
        self.viewed.contains(&(id, slot))
    }

    fn class_definition(&self, id: ClassId) -> Emit<&'a mir::Class> {
        match self.program.classes.get(id.0) {
            Some(class) => Ok(class),
            None => malformed(format!("MIR names missing class#{}", id.0)),
        }
    }

    /// A class's identity: its declaration and, for a specialization, its
    /// type arguments.
    fn class_identity(&self, id: ClassId) -> Emit<String> {
        let class = self.class_definition(id)?;
        if class.arguments.is_empty() {
            return Ok(class.declaration_name.clone());
        }
        let arguments = class
            .arguments
            .iter()
            .map(|argument| self.type_identity(argument))
            .collect::<Emit<Vec<_>>>()?;
        Ok(format!(
            "{}<{}>",
            class.declaration_name,
            arguments.join(",")
        ))
    }

    pub(super) fn class_symbol(&self, id: ClassId) -> Emit<String> {
        Ok(php_type_symbol(&self.class_identity(id)?))
    }

    /// The class that declares a compiler-known inline value type. PHP
    /// carries every inline value as an object of that class.
    pub(super) fn inline_class(&self, ty: crate::inline_value::InlineValueType) -> Emit<ClassId> {
        if ty == crate::inline_value::InlineValueType::Pointer {
            return malformed("a pointer is a PHP int and has no class");
        }
        if let Some(class) = ty.nominal_class() {
            return Ok(class);
        }
        match self
            .program
            .classes
            .iter()
            .find(|class| class.inline_copy_type() == Some(ty))
        {
            Some(class) => Ok(class.id),
            None => malformed(format!("MIR names no class for inline value {}", ty.name())),
        }
    }

    pub(super) fn inline_symbol(&self, ty: crate::inline_value::InlineValueType) -> Emit<String> {
        self.class_symbol(self.inline_class(ty)?)
    }

    pub(super) fn enum_symbol(&self, id: EnumId) -> Emit<String> {
        match self.program.enums.get(id.0) {
            Some(definition) => Ok(php_type_symbol(&definition.name)),
            None => malformed(format!("MIR names missing enum#{}", id.0)),
        }
    }

    pub(super) fn enum_case(&self, value: crate::enums::EnumValue) -> Emit<String> {
        let Some(definition) = self.program.enums.get(value.enum_id.0) else {
            return malformed("enum value names a missing enum");
        };
        let Some(case) = definition
            .cases
            .iter()
            .find(|case| case.id == value.case_id)
        else {
            return malformed("enum value names a missing case");
        };
        // MIR validation represents no enum with payload cases as a scalar.
        if definition.payload_type().is_some() {
            return malformed("a payload enum is represented as a scalar enum");
        }
        Ok(format!(
            "{}::{}",
            self.enum_symbol(value.enum_id)?,
            class_constant_name(&case.name)
        ))
    }

    /// The PHP class of a closure's function values.
    pub(super) fn closure_carrier(&self, id: mir::ClosureDescriptorId) -> String {
        format!("__DoriaClosureValue{}", id.0)
    }

    /// The PHP class of a closure's captures.
    pub(super) fn closure_environment(&self, id: mir::ClosureDescriptorId) -> String {
        format!("__DoriaClosureEnvironment{}", id.0)
    }

    /// The PHP function or static method that runs a closure's body.
    pub(super) fn closure_entry(&self, id: mir::ClosureDescriptorId) -> String {
        format!("__doriaClosureEntry{}", id.0)
    }

    /// The marker interface the PHP runtime declares for an interface's
    /// declaration. Every specialization of it shares the marker.
    pub(super) fn interface_symbol(&self, id: InterfaceTypeId) -> Emit<String> {
        match self.program.interface_types.get(id.0) {
            Some(interface_type) => Ok(interface::declaration_name(
                &interface_type.declaration_name,
            )),
            None if id == InterfaceTypeId::ERROR => Ok(interface::declaration_name("Error")),
            None => malformed(format!("MIR names missing interface#{}", id.0)),
        }
    }

    /// The PHP interface the runtime declares for one specialization of an
    /// interface: `__DoriaInterface_` and its resolved identity. A class
    /// implements the specializations it conforms to, and a type test or a
    /// mixed tag names exactly one. Error keeps its runtime marker.
    pub(super) fn interface_specialization_symbol(&self, id: InterfaceTypeId) -> Emit<String> {
        if id == InterfaceTypeId::ERROR {
            return Ok(interface::declaration_name("Error"));
        }
        Ok(format!(
            "__DoriaInterface_{}",
            hex_bytes(self.resolved_identity(&Type::Interface(id))?.as_bytes())
        ))
    }

    /// A type's resolved identity, spelled as the PHP runtime spells it in
    /// specialization and mixed tag names: a length-prefixed name and its
    /// bracketed, length-prefixed arguments.
    pub(super) fn resolved_identity(&self, ty: &Type) -> Emit<String> {
        let list = |arguments: &[Type]| -> Emit<String> {
            Ok(arguments
                .iter()
                .map(|argument| {
                    let identity = self.resolved_identity(argument)?;
                    Ok(format!("{}:{identity}", identity.len()))
                })
                .collect::<Emit<Vec<_>>>()?
                .join(""))
        };
        let nominal = |kind: &str, name: &str, arguments: &[Type]| -> Emit<String> {
            Ok(format!(
                "{kind}:{}:{name}[{}]",
                name.len(),
                list(arguments)?
            ))
        };
        let enumeration = |id: EnumId| -> Emit<String> {
            let Some(definition) = self.program.enums.get(id.0) else {
                return malformed(format!("MIR names missing enum#{}", id.0));
            };
            let name = &definition.declaration_name;
            Ok(if definition.arguments.is_empty() {
                format!("enum:{}:{name}", name.len())
            } else {
                format!(
                    "enum:{}:{name}[{}]",
                    name.len(),
                    list(&definition.arguments)?
                )
            })
        };
        let shared = |kind: &str, payload: &mir::SharedPayload| -> Emit<String> {
            let payload = match payload {
                mir::SharedPayload::Class(id) => Type::Class(*id),
                mir::SharedPayload::Collection(id) => Type::Collection(*id),
                mir::SharedPayload::Interface(id) => Type::Interface(*id),
            };
            Ok(format!("{kind}[{}]", self.resolved_identity(&payload)?))
        };
        Ok(match ty {
            Type::Scalar(ScalarType::Inline(InlineValueType::Pointer)) => "pointer".into(),
            Type::Scalar(ScalarType::Inline(inline)) => {
                self.resolved_identity(&Type::Class(self.inline_class(*inline)?))?
            }
            Type::Scalar(ScalarType::Enum(id)) => enumeration(*id)?,
            Type::PayloadEnum(payload) => enumeration(payload.id)?,
            Type::Scalar(scalar) => self.scalar_identity(*scalar)?,
            Type::String => "string".into(),
            Type::Mixed => "mixed".into(),
            Type::Collection(id) => self.collection_identity(*id)?,
            Type::Function(id) => self.function_identity(*id)?,
            Type::SharedReference(payload) => shared("SharedReference", payload)?,
            Type::WeakReference(payload) => shared("WeakReference", payload)?,
            Type::WritableSharedReference(payload) => shared("WritableSharedReference", payload)?,
            Type::WritableWeakReference(payload) => shared("WritableWeakReference", payload)?,
            Type::ReadonlySharedReferenceAccess(payload) => {
                shared("ReadonlySharedReferenceAccess", payload)?
            }
            Type::WritableSharedReferenceAccess(payload) => {
                shared("WritableSharedReferenceAccess", payload)?
            }
            Type::NullableMixed => self.nullable_identity(Type::Mixed)?,
            Type::NullableCollection(id) => self.nullable_identity(Type::Collection(*id))?,
            Type::NullablePayloadEnum(payload) => {
                self.nullable_identity(Type::PayloadEnum(*payload))?
            }
            Type::NullableFunction(id) => self.nullable_identity(Type::Function(*id))?,
            Type::NullableSharedReference(payload) => {
                self.nullable_identity(Type::SharedReference(*payload))?
            }
            Type::NullableWeakReference(payload) => {
                self.nullable_identity(Type::WeakReference(*payload))?
            }
            Type::NullableWritableSharedReference(payload) => {
                self.nullable_identity(Type::WritableSharedReference(*payload))?
            }
            Type::NullableWritableWeakReference(payload) => {
                self.nullable_identity(Type::WritableWeakReference(*payload))?
            }
            Type::NullableReadonlySharedReferenceAccess(payload) => {
                self.nullable_identity(Type::ReadonlySharedReferenceAccess(*payload))?
            }
            Type::NullableWritableSharedReferenceAccess(payload) => {
                self.nullable_identity(Type::WritableSharedReferenceAccess(*payload))?
            }
            Type::Class(id) => {
                let class = self.class_definition(*id)?;
                nominal("class", &class.declaration_name, &class.arguments)?
            }
            Type::Interface(id) if *id == InterfaceTypeId::ERROR => "Error".into(),
            Type::Interface(id) => match self.program.interface_types.get(id.0) {
                Some(interface_type) => nominal(
                    "interface",
                    &interface_type.declaration_name,
                    &interface_type.arguments,
                )?,
                None => return malformed(format!("MIR names missing interface#{}", id.0)),
            },
            Type::NullableScalar(scalar) => self.nullable_identity(Type::Scalar(*scalar))?,
            Type::NullableString => self.nullable_identity(Type::String)?,
            Type::NullableClass(id) => self.nullable_identity(Type::Class(*id))?,
            Type::NullableInterface(id) => self.nullable_identity(Type::Interface(*id))?,
            Type::Region(region) => self.region_identity(*region)?,
            Type::NullableRegion(region) => self.nullable_identity(Type::Region(*region))?,
            Type::ForeignAggregate(aggregate) => self.aggregate_identity(aggregate.id)?,
            Type::NullableForeignAggregate(aggregate) => {
                self.nullable_identity(Type::ForeignAggregate(*aggregate))?
            }
            // A closure environment is no value a program names.
            Type::ClosureEnvironment(_) => {
                return malformed("a closure environment is a type argument")
            }
        })
    }

    /// A region's identity: its source name, and for a typed array region
    /// the identity of the array it views.
    fn region_identity(&self, region: mir::RegionType) -> Emit<String> {
        Ok(match region.array {
            None => region.access.source_name().to_string(),
            Some(array) => format!(
                "{}[{}]",
                region.access.array_source_name(),
                self.collection_identity(array)?
            ),
        })
    }

    fn nullable_identity(&self, value: Type) -> Emit<String> {
        Ok(format!("nullable[{}]", self.resolved_identity(&value)?))
    }

    fn collection_identity(&self, id: mir::CollectionTypeId) -> Emit<String> {
        let Some(collection) = self.program.collection_types.get(id.0) else {
            return malformed(format!("MIR names missing collection#{}", id.0));
        };
        let value = self.resolved_identity(&collection.value)?;
        let key = || match &collection.key {
            Some(key) => self.resolved_identity(key),
            None => malformed("a keyed collection has no key type"),
        };
        Ok(match collection.kind {
            mir::CollectionKind::Bytes => "Bytes".into(),
            mir::CollectionKind::ForeignString(encoding) => encoding.source_name().into(),
            mir::CollectionKind::TypedArray => format!("array[{value}]"),
            mir::CollectionKind::List => format!("List[{value}]"),
            mir::CollectionKind::Dictionary => format!("Dictionary[{}][{value}]", key()?),
            mir::CollectionKind::SortedDictionary => {
                format!("SortedDictionary[{}][{value}]", key()?)
            }
            mir::CollectionKind::Set => format!("Set[{value}]"),
            mir::CollectionKind::SortedSet => format!("SortedSet[{value}]"),
            mir::CollectionKind::PriorityQueue => format!("PriorityQueue[{value}]"),
            mir::CollectionKind::Deque => format!("Deque[{value}]"),
        })
    }

    /// A function type's identity: its invocation mode, its parameters
    /// with their ownership, its return, its checked errors and the
    /// parameter its returned borrow comes from.
    fn function_identity(&self, id: mir::FunctionTypeId) -> Emit<String> {
        let Some(function) = self.program.function_types.get(id.0) else {
            return malformed(format!("MIR names missing function type#{}", id.0));
        };
        let length_prefixed = |identities: Vec<String>| {
            identities
                .into_iter()
                .map(|identity| format!("{}:{identity}", identity.len()))
                .collect::<String>()
        };
        let invocation = match function.invocation_mode {
            mir::FunctionInvocationMode::Readonly => "readonly",
            mir::FunctionInvocationMode::Writable => "writable",
            mir::FunctionInvocationMode::Once => "once",
        };
        let parameters = function
            .parameters
            .iter()
            .map(|parameter| {
                let ownership = match parameter.mode {
                    mir::FunctionParameterMode::Readonly => "readonly",
                    mir::FunctionParameterMode::Writable => "writable",
                    mir::FunctionParameterMode::Take => "take",
                };
                Ok(format!(
                    "{ownership}:{}",
                    self.resolved_identity(&parameter.ty)?
                ))
            })
            .collect::<Emit<Vec<_>>>()?;
        let return_type = match &function.return_type {
            mir::ReturnType::Void => "void".into(),
            mir::ReturnType::Value(ty) => self.resolved_identity(ty)?,
        };
        let effects = function
            .checked_effects
            .iter()
            .map(|effect| match effect {
                mir::CheckedEffect::Any => Ok("Error".into()),
                mir::CheckedEffect::Interface(id) => self.resolved_identity(&Type::Interface(*id)),
                mir::CheckedEffect::Concrete(descriptor) => {
                    match self.program.error_descriptors.get(descriptor.0) {
                        Some(descriptor) => self.resolved_identity(&Type::Class(descriptor.class)),
                        None => malformed("function type names a missing error"),
                    }
                }
            })
            .collect::<Emit<Vec<_>>>()?;
        let borrow = match function.return_borrow {
            None => "owned".into(),
            Some(borrow) => {
                let mir::BorrowSource::Parameter(index) = borrow.source else {
                    return malformed("a function type's returned borrow names its receiver");
                };
                format!(
                    "{}-{}-parameter-{index}",
                    match borrow.kind {
                        mir::ReturnBorrowKind::Value => "value",
                        mir::ReturnBorrowKind::Retained => "retained",
                    },
                    if borrow.writable {
                        "writable"
                    } else {
                        "readonly"
                    }
                )
            }
        };
        Ok(format!(
            "function:{invocation}:params[{}]:return[{return_type}]:effects[{}]:borrow[{borrow}]",
            length_prefixed(parameters),
            length_prefixed(effects)
        ))
    }

    /// The PHP method an interface call dispatches to: the method's own
    /// name, or its view method's when a class represents it differently.
    pub(super) fn interface_method(&self, id: InterfaceTypeId, slot: usize) -> Emit<String> {
        let (name, identity) = self.interface_method_identity(id, slot)?;
        if self.viewed(id, slot) {
            let interface = self.resolved_identity(&Type::Interface(id))?;
            return Ok(format!(
                "__doriaView_{}",
                hex_bytes(format!("{interface}::{identity}").as_bytes())
            ));
        }
        Ok(Self::member_symbol(&name, &identity))
    }

    /// The PHP method of the interface method's name, as a class declares
    /// the method it implements it with.
    pub(super) fn interface_member(&self, id: InterfaceTypeId, slot: usize) -> Emit<String> {
        let (name, identity) = self.interface_method_identity(id, slot)?;
        Ok(Self::member_symbol(&name, &identity))
    }

    fn interface_method_identity(
        &self,
        id: InterfaceTypeId,
        slot: usize,
    ) -> Emit<(String, String)> {
        let Some(method) = self
            .program
            .interface_types
            .get(id.0)
            .and_then(|interface_type| interface_type.methods.get(slot))
        else {
            return malformed("interface call names a missing method");
        };
        Ok((
            method.name.clone(),
            self.identity(&method.name, &method.arguments)?,
        ))
    }

    /// A callable's identity: its name and its own type arguments.
    fn callable_identity(&self, name: &str, function: &mir::Function) -> Emit<String> {
        self.identity(name, &function.type_arguments)
    }

    /// A name with type arguments, as specialization symbols spell it.
    fn identity(&self, name: &str, type_arguments: &[Type]) -> Emit<String> {
        if type_arguments.is_empty() {
            return Ok(name.to_string());
        }
        let arguments = type_arguments
            .iter()
            .map(|argument| self.type_identity(argument))
            .collect::<Emit<Vec<_>>>()?;
        Ok(format!("{name}<{}>", arguments.join(",")))
    }

    /// The PHP function a top-level Doria function becomes.
    pub(super) fn function_symbol(&self, function: &mir::Function) -> Emit<String> {
        if function.method.is_some() {
            return malformed("a method has no function symbol");
        }
        Ok(php_function_name(
            &self.callable_identity(&function.name, function)?,
        ))
    }

    /// The PHP method a Doria method becomes in its class.
    pub(super) fn method_symbol(&self, function: &mir::Function) -> Emit<String> {
        if self.adapted(function.id) {
            let Some(method) = &function.method else {
                return malformed("a function has no method symbol");
            };
            let identity = self.callable_identity(&method.name, function)?;
            return Ok(Self::member_symbol(
                &method.name,
                &format!("{identity}::<exact>"),
            ));
        }
        self.dispatch_symbol(function)
    }

    /// The PHP method a call that dispatches a Doria method names: its
    /// virtual family's, which an adapted method's return adapter declares.
    pub(super) fn dispatch_symbol(&self, function: &mir::Function) -> Emit<String> {
        let Some(method) = &function.method else {
            return malformed("a function has no method symbol");
        };
        let identity = self.callable_identity(&method.name, function)?;
        Ok(Self::member_symbol(&method.name, &identity))
    }

    /// The PHP method a Doria member becomes. A plain identifier keeps its
    /// name; a specialization, or a compiler-named member such as a
    /// property accessor (`quantity::get`), spells its whole identity, so a
    /// class method and the interface method it implements agree.
    fn member_symbol(name: &str, identity: &str) -> String {
        let identifier = !name.is_empty()
            && name.chars().enumerate().all(|(index, character)| {
                character == '_'
                    || character.is_ascii_alphabetic()
                    || index > 0 && character.is_ascii_digit()
            });
        if identifier && identity == name {
            return name.to_string();
        }
        format!("__doriaMethod_{}", hex_bytes(identity.as_bytes()))
    }

    /// A type's identity inside a specialization's symbol.
    fn type_identity(&self, ty: &Type) -> Emit<String> {
        Ok(match ty {
            Type::Scalar(scalar) => self.scalar_identity(*scalar)?,
            Type::NullableScalar(scalar) => format!("?{}", self.scalar_identity(*scalar)?),
            Type::String => "string".into(),
            Type::NullableString => "?string".into(),
            Type::Mixed => "mixed".into(),
            Type::NullableMixed => "?mixed".into(),
            Type::Class(id) => self.class_identity(*id)?,
            Type::NullableClass(id) => format!("?{}", self.class_identity(*id)?),
            Type::Interface(id) => self.interface_identity(*id)?,
            Type::NullableInterface(id) => format!("?{}", self.interface_identity(*id)?),
            Type::PayloadEnum(payload) => self.scalar_identity(ScalarType::Enum(payload.id))?,
            Type::NullablePayloadEnum(payload) => {
                format!("?{}", self.scalar_identity(ScalarType::Enum(payload.id))?)
            }
            // Every other type spells its resolved identity, which no
            // declaration name can take.
            Type::Collection(_)
            | Type::NullableCollection(_)
            | Type::Function(_)
            | Type::NullableFunction(_)
            | Type::SharedReference(_)
            | Type::WeakReference(_)
            | Type::WritableSharedReference(_)
            | Type::WritableWeakReference(_)
            | Type::NullableSharedReference(_)
            | Type::NullableWeakReference(_)
            | Type::NullableWritableSharedReference(_)
            | Type::NullableWritableWeakReference(_)
            | Type::ReadonlySharedReferenceAccess(_)
            | Type::WritableSharedReferenceAccess(_)
            | Type::NullableReadonlySharedReferenceAccess(_)
            | Type::NullableWritableSharedReferenceAccess(_)
            | Type::Region(_)
            | Type::NullableRegion(_)
            | Type::ForeignAggregate(_)
            | Type::NullableForeignAggregate(_) => self.resolved_identity(ty)?,
            Type::ClosureEnvironment(_) => {
                return malformed("a closure environment is a type argument")
            }
        })
    }

    /// A foreign struct or union's identity: its declaration name.
    pub(super) fn aggregate_identity(&self, id: mir::ForeignAggregateId) -> Emit<String> {
        match self.program.foreign_aggregates.get(id.0) {
            Some(definition) if definition.id == id => Ok(format!("foreign:{}", definition.name)),
            _ => malformed(format!("MIR names missing foreign aggregate#{}", id.0)),
        }
    }

    fn interface_identity(&self, id: InterfaceTypeId) -> Emit<String> {
        match self.program.interface_types.get(id.0) {
            Some(interface_type) => Ok(interface_type.name.clone()),
            None => malformed(format!("MIR names missing interface#{}", id.0)),
        }
    }

    fn scalar_identity(&self, scalar: ScalarType) -> Emit<String> {
        Ok(match scalar {
            ScalarType::Integer(integer) => integer.source_name().to_string(),
            ScalarType::Float(FloatType::Float32) => "float32".into(),
            ScalarType::Float(FloatType::Float64) => "float".into(),
            ScalarType::Bool => "bool".into(),
            ScalarType::Enum(id) => match self.program.enums.get(id.0) {
                Some(definition) => definition.name.clone(),
                None => return malformed(format!("MIR names missing enum#{}", id.0)),
            },
            ScalarType::Inline(InlineValueType::Pointer) => "pointer".into(),
            ScalarType::Inline(inline) => self.class_identity(self.inline_class(inline)?)?,
        })
    }

    /// The PHP type declaration for a value of `ty`, when PHP has one that
    /// holds exactly the values MIR gives it.
    pub(super) fn type_hint(&self, ty: &Type) -> Option<String> {
        let nullable = |hint: Option<String>| hint.map(|hint| format!("?{hint}"));
        match ty {
            Type::Scalar(scalar) => self.scalar_hint(*scalar),
            Type::NullableScalar(scalar) => nullable(self.scalar_hint(*scalar)),
            Type::String => Some("string".into()),
            Type::NullableString => Some("?string".into()),
            Type::Class(id) => self.class_symbol(*id).ok(),
            Type::NullableClass(id) => nullable(self.class_symbol(*id).ok()),
            Type::Interface(id) => self.interface_symbol(*id).ok(),
            Type::NullableInterface(id) => nullable(self.interface_symbol(*id).ok()),
            Type::Collection(id) => self.collection_hint(*id),
            Type::NullableCollection(id) => nullable(self.collection_hint(*id)),
            Type::PayloadEnum(ty) => self.enum_symbol(ty.id).ok(),
            // PHP's `mixed` holds `null` as well.
            Type::Mixed | Type::NullableMixed => Some("mixed".into()),
            // Every function value is a carrier of this interface.
            Type::Function(_) => Some("__DoriaFunctionValue".into()),
            Type::NullableFunction(_) => Some("?__DoriaFunctionValue".into()),
            Type::Region(kind) if kind.array.is_none() => Some("__DoriaByteRegion".into()),
            Type::NullableRegion(kind) if kind.array.is_none() => Some("?__DoriaByteRegion".into()),
            Type::Region(_) => Some("__DoriaArrayRegion".into()),
            Type::NullableRegion(_) => Some("?__DoriaArrayRegion".into()),
            Type::NullablePayloadEnum(ty) => nullable(self.enum_symbol(ty.id).ok()),
            // A foreign struct or union is its bytes in the target's C
            // layout (Decision 0148 section 23).
            Type::ForeignAggregate(_) => Some("string".into()),
            Type::NullableForeignAggregate(_) => Some("?string".into()),
            Type::NullableSharedReference(_)
            | Type::NullableWeakReference(_)
            | Type::NullableWritableSharedReference(_)
            | Type::NullableWritableWeakReference(_)
            | Type::NullableReadonlySharedReferenceAccess(_)
            | Type::NullableWritableSharedReferenceAccess(_) => Some("?__DoriaSharedHandle".into()),
            ty if super::shared::is_handle(ty) => Some("__DoriaSharedHandle".into()),
            _ => None,
        }
    }

    fn collection_hint(&self, id: mir::CollectionTypeId) -> Option<String> {
        let collection = self.program.collection_types.get(id.0)?;
        Some(
            super::collections::Storage::of(collection)
                .type_hint()
                .to_string(),
        )
    }

    fn scalar_hint(&self, scalar: ScalarType) -> Option<String> {
        match scalar {
            ScalarType::Integer(_) => Some("int".into()),
            ScalarType::Float(_) => Some("float".into()),
            ScalarType::Bool => Some("bool".into()),
            ScalarType::Enum(id) => self.enum_symbol(id).ok(),
            // A pointer is a PHP `int` holding the address (Decision 0148,
            // amendment of 2026-12-18).
            ScalarType::Inline(InlineValueType::Pointer) => Some("int".into()),
            ScalarType::Inline(inline) => self.inline_symbol(inline).ok(),
        }
    }
}

/// The PHP name of a class constant: a class's own constant or an enum
/// case. PHP reserves `class`, in any letter case, for the class name, so
/// a constant Doria names `class` takes a prefix no Doria name starts with.
pub(super) fn class_constant_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("class") {
        format!("__doriaConstant_{name}")
    } else {
        name.to_string()
    }
}
