//! Which string operands a backend may read where they are stored.
//!
//! A string that a local, property or static holds is kept alive by that
//! place, so an operation that only reads it needs no reference of its own,
//! as long as nothing replaces the string before the operation ends. Runtime
//! operations never do. The operands evaluated in between could.

use super::*;

impl StringExpression {
    /// Whether the value is a string that a place in the program holds.
    pub fn is_stored(&self) -> bool {
        matches!(
            self,
            Self::Local(_)
                | Self::NullableLocalAssumeNonNull(_)
                | Self::Property { .. }
                | Self::Static(_)
        )
    }

    /// Whether evaluating this leaves every stored string in its place.
    pub fn keeps_stored_strings(&self) -> bool {
        match self {
            Self::Literal(_) | Self::Constant { .. } => true,
            Self::Concat(parts) => parts.iter().all(Self::keeps_stored_strings),
            Self::Display(value) => value.keeps_stored_strings(),
            _ => self.is_stored(),
        }
    }
}

impl Rvalue {
    /// Whether evaluating this leaves every stored string in its place.
    pub fn keeps_stored_strings(&self) -> bool {
        match self {
            Self::Value(value) | Self::NullableScalar(NullableScalarExpression::Value(value)) => {
                value.keeps_stored_strings()
            }
            Self::NullableScalar(value) => matches!(
                value,
                NullableScalarExpression::Null(_)
                    | NullableScalarExpression::Local { .. }
                    | NullableScalarExpression::Property { .. }
                    | NullableScalarExpression::Static { .. }
            ),
            Self::String(value) | Self::NullableString(NullableStringExpression::String(value)) => {
                value.keeps_stored_strings()
            }
            Self::NullableString(value) => matches!(
                value,
                NullableStringExpression::Null
                    | NullableStringExpression::Local(_)
                    | NullableStringExpression::Property { .. }
                    | NullableStringExpression::Static(_)
            ),
            _ => false,
        }
    }
}

impl ValueExpression {
    fn keeps_stored_strings(&self) -> bool {
        match self {
            Self::Integer(value) => value.keeps_stored_strings(),
            Self::Float(value) => {
                matches!(value, FloatExpression::Use { operand, .. } if operand.keeps_stored_strings())
            }
            Self::Bool(value) => {
                matches!(value, BoolExpression::Use { operand } if operand.keeps_stored_strings())
            }
            Self::Enum(_) | Self::Inline(_) => false,
        }
    }
}

impl IntegerExpression {
    fn keeps_stored_strings(&self) -> bool {
        match self {
            Self::Use { operand, .. } => operand.keeps_stored_strings(),
            Self::Unary { operand, .. } => operand.keeps_stored_strings(),
            Self::Binary { left, right, .. } => {
                left.keeps_stored_strings() && right.keeps_stored_strings()
            }
            Self::Convert { value, .. } => value.keeps_stored_strings(),
            _ => false,
        }
    }
}

impl Operand {
    fn keeps_stored_strings(&self) -> bool {
        matches!(
            self,
            Self::Scalar(_)
                | Self::Constant { .. }
                | Self::Local(_)
                | Self::NullablePayload(_)
                | Self::Static(_)
                | Self::Property { .. }
                | Self::RegionLength(_)
        )
    }
}
