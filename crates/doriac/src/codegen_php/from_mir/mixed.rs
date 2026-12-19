//! Mixed values written as PHP.
//!
//! A mixed value is a counted `__DoriaMixedValue` box: its type tag and its
//! payload. Copies of the value share the box. An owning copy holds one
//! claim, the last claim drops a payload the box owns, and taking the
//! payload out needs that last claim, as MIR's mixed ownership does. A
//! class payload answers a type test for any class derived from the tested
//! one; every other tag answers only its exact type.

use super::body::Walk;
use super::{malformed, Emit};
use crate::codegen_php::emit_php_string_literal;
use crate::mir::{
    self, BoolExpression, MixedExpression, MixedOwnership, MixedTag, NullableMixedExpression,
};

impl Walk<'_, '_> {
    /// The tag a mixed value of `tag`'s type carries, as the PHP runtime
    /// spells it.
    fn mixed_tag(&self, tag: MixedTag) -> Emit<String> {
        let names = &self.context.names;
        let text = match tag {
            MixedTag::Bool => "bool".into(),
            MixedTag::Integer(ty) => ty.source_name().into(),
            MixedTag::Float(ty) => ty.source_name().into(),
            MixedTag::String => "string".into(),
            MixedTag::Class(id) => format!("class:{}", self.context.class(id)?.name),
            MixedTag::Interface(id) if id == mir::InterfaceTypeId::ERROR => "error".into(),
            MixedTag::Interface(id) => {
                format!("interface:{}", names.interface_specialization_symbol(id)?)
            }
            MixedTag::Enum(id) => self.enum_tag(id)?,
            MixedTag::PayloadEnum(ty) => self.enum_tag(ty.id)?,
            MixedTag::Function(id) => names.resolved_identity(&mir::Type::Function(id))?,
            MixedTag::Inline(ty) => {
                let class = names.inline_class(ty)?;
                format!("class:{}", self.context.class(class)?.name)
            }
            // A pointer's tag names its access and pointee, or a C
            // function pointer's signature, as checking spells the type.
            MixedTag::Pointer(id) => match self.context.program.pointer_types.get(id.0) {
                Some(pointer) if pointer.id == id => format!("pointer:{}", pointer.name),
                _ => return malformed(format!("MIR names missing pointer type#{}", id.0)),
            },
            MixedTag::ForeignAggregate(ty) => names.aggregate_identity(ty.id)?,
            // A C boundary value is distinct from the integer of its width.
            MixedTag::Boundary(boundary) => format!("boundary:{}", boundary.short_name()),
        };
        Ok(emit_php_string_literal(&text))
    }

    /// An enum's tag: its name, or a specialization's resolved identity.
    fn enum_tag(&self, id: crate::enums::EnumId) -> Emit<String> {
        let Some(definition) = self.context.program.enums.get(id.0) else {
            return malformed(format!("MIR names missing enum#{}", id.0));
        };
        if definition.arguments.is_empty() {
            Ok(format!("enum:{}", definition.name))
        } else {
            self.context
                .names
                .resolved_identity(&mir::Type::Scalar(mir::ScalarType::Enum(id)))
        }
    }

    fn mixed_box(&self, tag: &str, payload: String, payload_owned: bool) -> String {
        format!("__doria_box_counted_mixed({tag}, {payload}, {payload_owned})")
    }

    pub(super) fn mixed(&mut self, value: &MixedExpression) -> Emit<String> {
        match value {
            MixedExpression::Null => Ok("__doria_box_counted_mixed('null', null, false)".into()),
            MixedExpression::Local { local, transfer } => self.operand_local(*local, *transfer),
            MixedExpression::Property { object, property } => self.property(*object, *property),
            MixedExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            MixedExpression::BoxValue { value, tag } => {
                let tag = self.mixed_tag(*tag)?;
                let value = self.value(value)?;
                Ok(self.mixed_box(&tag, value, false))
            }
            MixedExpression::BoxForeignAggregate(value) => {
                let tag = self.mixed_tag(MixedTag::ForeignAggregate(value.ty()))?;
                let value = self.foreign_aggregate(value)?;
                Ok(self.mixed_box(&tag, value, false))
            }
            MixedExpression::BoxString { value, .. } => {
                let value = self.string(value)?;
                Ok(self.mixed_box("'string'", value, false))
            }
            MixedExpression::BoxClass {
                value,
                payload_owned,
            } => {
                let tag = self.mixed_tag(MixedTag::Class(value.class()))?;
                let value = self.class_value(value)?;
                Ok(self.mixed_box(&tag, value, *payload_owned))
            }
            MixedExpression::BoxInterface {
                value,
                payload_owned,
            } => {
                let tag = self.mixed_tag(MixedTag::Interface(value.interface))?;
                let value = self.interface(&value.value)?;
                Ok(self.mixed_box(&tag, value, *payload_owned))
            }
            MixedExpression::BoxPayloadEnum { value } => {
                let tag = self.mixed_tag(MixedTag::PayloadEnum(value.ty()))?;
                let value = self.payload_enum(value)?;
                Ok(self.mixed_box(&tag, value, true))
            }
            MixedExpression::BoxFunction {
                value,
                payload_owned,
            } => {
                let tag = self.mixed_tag(MixedTag::Function(value.function_type()))?;
                let value = self.function_value(value)?;
                Ok(self.mixed_box(&tag, value, *payload_owned))
            }
            MixedExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                transfer,
                remove,
            } => {
                let element =
                    self.element(*collection, index, *positional, *remove, *index_span)?;
                // An owning read of an element shares its payload: the copy
                // holds a claim of its own.
                Ok(if *transfer && !*remove {
                    format!("{element}->claim()")
                } else {
                    element
                })
            }
        }
    }

    pub(super) fn nullable_mixed(&mut self, value: &NullableMixedExpression) -> Emit<String> {
        match value {
            NullableMixedExpression::Null => Ok("null".into()),
            NullableMixedExpression::Mixed(value) => self.mixed(value),
            NullableMixedExpression::BoxNullablePayloadEnum(value) => {
                let tag = self.mixed_tag(MixedTag::PayloadEnum(value.ty()))?;
                let value = self.nullable_payload_enum(value)?;
                Ok(format!(
                    "__doria_box_counted_nullable_mixed({tag}, {value})"
                ))
            }
            NullableMixedExpression::Local { local, transfer } => {
                self.operand_local(*local, *transfer)
            }
            NullableMixedExpression::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                transfer,
                remove,
            } => {
                let element =
                    self.element(*collection, index, *positional, *remove, *index_span)?;
                Ok(if *transfer && !*remove {
                    format!("{element}?->claim()")
                } else {
                    element
                })
            }
            NullableMixedExpression::CollectionGet {
                collection,
                key,
                index_span,
                access,
            } => self.optional_element(*collection, key, *access, *index_span),
            NullableMixedExpression::Property { object, property } => {
                self.property(*object, *property)
            }
            NullableMixedExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            NullableMixedExpression::Coalesce { left, right, .. } => {
                // The value kept holds a claim of its own unless the side
                // that gave it already owned one.
                let claim = |ownership: MixedOwnership, value: String| {
                    if ownership == MixedOwnership::Owned {
                        value
                    } else {
                        format!("{value}?->claim()")
                    }
                };
                let left_ownership = left.ownership();
                let right_ownership = right.ownership();
                let left = self.nullable_mixed(left)?;
                let right = self.nullable_mixed(right)?;
                Ok(format!(
                    "({} ?? {})",
                    claim(left_ownership, left),
                    claim(right_ownership, right)
                ))
            }
        }
    }

    pub(super) fn mixed_bool(&mut self, value: &BoolExpression) -> Emit<String> {
        match value {
            BoolExpression::NullableMixedIsPresent(value) => {
                let owned = value.ownership() == MixedOwnership::Owned;
                let value = self.nullable_mixed(value)?;
                Ok(if owned {
                    format!("__doria_mixed_present_released({value})")
                } else {
                    format!("({value} !== null)")
                })
            }
            BoolExpression::MixedIs { mixed, tag } => {
                let owned = mixed.ownership() == MixedOwnership::Owned;
                let value = self.mixed(mixed)?;
                let test = match tag {
                    MixedTag::Class(class) => format!(
                        "__doria_mixed_is_class({value}, {}::class, {owned})",
                        self.context.names.class_symbol(*class)?
                    ),
                    _ => format!(
                        "__doria_mixed_is_tag({value}, {}, {owned})",
                        self.mixed_tag(*tag)?
                    ),
                };
                Ok(test)
            }
            _ => malformed("mixed test of another kind"),
        }
    }

    /// The payload a mixed local holds. A transfer takes the payload out
    /// and empties the local.
    pub(super) fn mixed_payload(&self, mixed: mir::LocalId, transfer: bool) -> Emit<String> {
        let local = self.local(mixed)?;
        Ok(if transfer {
            format!("__doria_mixed_take({local})")
        } else {
            format!("{local}->value()")
        })
    }
}

pub(in crate::codegen_php) const RUNTIME: &str = r#"function __doria_box_counted_mixed(string $typeTag, mixed $value, bool $payloadOwned): __DoriaMixedValue
{
    if ($typeTag === 'float32') { $value = unpack('G', pack('G', $value))[1]; }
    return new __DoriaMixedValue($typeTag, $value, true, $payloadOwned);
}

function __doria_box_counted_nullable_mixed(string $typeTag, mixed $value): ?__DoriaMixedValue
{
    return $value === null ? null : new __DoriaMixedValue($typeTag, $value, true, true);
}

// Whether a mixed value holds an object of `class` or a class derived from
// it. An owned value is released once tested.
function __doria_mixed_is_class(__DoriaMixedValue $value, string $class, bool $owned): bool
{
    $matches = str_starts_with($value->tag(), 'class:') && $value->value() instanceof $class;
    if ($owned) { $value->release(); }
    return $matches;
}

function __doria_mixed_holds(?__DoriaMixedValue $value, string $type): bool
{
    return $value !== null && $value->value() instanceof $type;
}

function __doria_mixed_is_tag(__DoriaMixedValue $value, string $typeTag, bool $owned): bool
{
    $matches = $value->is($typeTag);
    if ($owned) { $value->release(); }
    return $matches;
}

function __doria_mixed_present_released(?__DoriaMixedValue $value): bool
{
    $value?->release();
    return $value !== null;
}

// Takes the payload out of the mixed value a variable holds. The variable
// no longer holds the value.
function __doria_mixed_take(?__DoriaMixedValue &$place): mixed
{
    $value = $place;
    $place = null;
    return $value->take();
}

"#;
