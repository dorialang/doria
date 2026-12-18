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
use super::{malformed, not_yet, Emit};
use crate::class_layout::ClassId;
use crate::enums::EnumId;
use crate::mir::{self, InterfaceTypeId, ScalarType, Type};
use crate::numeric::FloatType;

pub(in crate::codegen_php) struct Names<'a> {
    program: &'a mir::Program,
}

impl<'a> Names<'a> {
    pub(super) fn new(program: &'a mir::Program) -> Self {
        Self { program }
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
        let class = self.class_definition(id)?;
        if class.source_span.source.is_compiler_owned() && !class.arguments.is_empty() {
            // The shared PHP runtime names its own specializations.
            return not_yet("specializations of compiler-known classes");
        }
        Ok(php_type_symbol(&self.class_identity(id)?))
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
        if definition.payload_type().is_some() {
            return not_yet("payload enums");
        }
        Ok(format!(
            "{}::{}",
            self.enum_symbol(value.enum_id)?,
            case_name(&case.name)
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
        Ok(match ty {
            Type::Scalar(ScalarType::Enum(id)) => match self.program.enums.get(id.0) {
                Some(definition) => format!("enum:{}:{}", definition.name.len(), definition.name),
                None => return malformed(format!("MIR names missing enum#{}", id.0)),
            },
            Type::Scalar(scalar) => self.scalar_identity(*scalar)?,
            Type::String => "string".into(),
            Type::Mixed => "mixed".into(),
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
            _ => {
                return not_yet("type arguments other than values, strings, classes and interfaces")
            }
        })
    }

    fn nullable_identity(&self, value: Type) -> Emit<String> {
        Ok(format!("nullable[{}]", self.resolved_identity(&value)?))
    }

    pub(super) fn interface_method(&self, id: InterfaceTypeId, slot: usize) -> Emit<String> {
        let Some(method) = self
            .program
            .interface_types
            .get(id.0)
            .and_then(|interface_type| interface_type.methods.get(slot))
        else {
            return malformed("interface call names a missing method");
        };
        let identity = self.identity(&method.name, &method.arguments)?;
        Ok(Self::member_symbol(&method.name, &identity))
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
        if function.source_span.source.is_compiler_owned() && !function.type_arguments.is_empty() {
            return not_yet("specializations of compiler-known functions");
        }
        Ok(php_function_name(
            &self.callable_identity(&function.name, function)?,
        ))
    }

    /// The PHP method a Doria method becomes in its class.
    pub(super) fn method_symbol(&self, function: &mir::Function) -> Emit<String> {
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
            _ => {
                return not_yet("type arguments other than values, strings, classes and interfaces")
            }
        })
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
            ScalarType::Inline(_) => return not_yet("inline values"),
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
            _ => None,
        }
    }

    fn scalar_hint(&self, scalar: ScalarType) -> Option<String> {
        match scalar {
            ScalarType::Integer(_) => Some("int".into()),
            ScalarType::Float(_) => Some("float".into()),
            ScalarType::Bool => Some("bool".into()),
            ScalarType::Enum(id) => self.enum_symbol(id).ok(),
            ScalarType::Inline(_) => None,
        }
    }
}

/// An enum case's PHP name. PHP reserves `class` as a constant name.
pub(super) fn case_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("class") {
        format!("__doriaCase_{name}")
    } else {
        name.to_string()
    }
}
