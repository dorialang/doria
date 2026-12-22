//! Property defaults in PHP output from MIR. A property whose default the
//! source writes as a constant expression (`mir::ConstantExpression`, which
//! MIR keeps in its class's constructor) is declared with that expression
//! when PHP holds the property's value itself: a scalar, a unit enum case,
//! a string, `null`, or a list of those, which PHP copies per object. Its
//! initialization in the constructor is then left out, and a constructor
//! the source does not declare is left out when nothing else remains.

use crate::collections::HashSet;

use super::collections::Storage;
use super::{Context, Emit};
use crate::class_layout::PropertyId;
use crate::mir::{self, ConstantExpression, ConstantOperator, FunctionId, Type};

/// The properties PHP output declares with their default.
pub(super) fn declared(program: &mir::Program) -> HashSet<PropertyId> {
    let mut declared = HashSet::default();
    for class in &program.classes {
        let Some(constructor) = class.constructor.and_then(|id| program.functions.get(id.0)) else {
            continue;
        };
        for (property, value) in &constructor.structure.property_defaults {
            let declarable = class
                .properties
                .iter()
                .find(|candidate| candidate.id == *property && !candidate.inherited)
                .is_some_and(|property| holds_value(program, &property.ty, value));
            if declarable && writes_value(program, value) {
                declared.insert(*property);
            }
        }
    }
    declared
}

/// The implicit constructors that do nothing once the defaults they write
/// are declared, other than run their parent's constructor when PHP leaves
/// that out too: PHP declares no constructor for them, and a call of one
/// does nothing.
pub(super) fn empty_constructors(
    program: &mir::Program,
    declared: &HashSet<PropertyId>,
) -> HashSet<FunctionId> {
    let mut empty = HashSet::default();
    for class in &program.classes {
        if constructor_is_empty(program, class, declared) {
            empty.extend(class.constructor);
        }
    }
    empty
}

/// Whether a class's constructor does nothing PHP must write: it has none,
/// or its implicit constructor only writes declared defaults and runs a
/// parent constructor that does nothing either.
fn constructor_is_empty(
    program: &mir::Program,
    class: &mir::Class,
    declared: &HashSet<PropertyId>,
) -> bool {
    let parent = class
        .parent
        .and_then(|parent| program.classes.get(parent.0));
    let parent_empty = parent.is_none_or(|parent| constructor_is_empty(program, parent, declared));
    let Some(constructor) = class.constructor else {
        return parent_empty;
    };
    let parent_constructor = parent.and_then(|parent| parent.constructor);
    parent_empty
        && program
            .readable
            .implicit_constructors
            .contains(&constructor)
        && program
            .functions
            .get(constructor.0)
            .is_some_and(|function| {
                function.params.len() == 1
                    && function.blocks.iter().all(|block| {
                        matches!(
                            block.terminator,
                            mir::Terminator::Jump(_) | mir::Terminator::ReturnVoid
                        ) && block.statements.iter().all(|statement| match statement {
                            mir::Statement::AssignProperty {
                                property,
                                kind: mir::PropertyWriteKind::Initialize,
                                ..
                            } => declared.contains(property),
                            mir::Statement::CallVoid { function, .. } => {
                                Some(*function) == parent_constructor
                            }
                            _ => false,
                        })
                    })
            })
}

/// Whether PHP holds `value`, a default of a property of type `ty`, itself,
/// which a declaration can give: PHP builds no object in a declaration.
/// A list is a PHP array, which PHP copies per object; an empty one holds
/// nothing, and any other holds values of its element type.
fn holds_value(program: &mir::Program, ty: &Type, value: &ConstantExpression) -> bool {
    match ty {
        Type::Scalar(scalar) | Type::NullableScalar(scalar) => {
            !matches!(scalar, mir::ScalarType::Inline(_))
        }
        Type::String | Type::NullableString => true,
        Type::Collection(id) => program
            .collection_types
            .get(id.0)
            .is_some_and(|collection| {
                let ConstantExpression::Array(elements) = value else {
                    return false;
                };
                collection.kind == mir::CollectionKind::List
                    && matches!(Storage::of(collection), Storage::List)
                    && elements
                        .iter()
                        .all(|element| holds_value(program, &collection.value, &element.value))
            }),
        _ => false,
    }
}

/// Whether every value the expression names is one PHP writes as a
/// constant expression.
fn writes_value(program: &mir::Program, value: &ConstantExpression) -> bool {
    let plain = |value: &mir::StaticValue| {
        !super::builds_object(value)
            && !matches!(
                value,
                mir::StaticValue::PayloadEnum(_) | mir::StaticValue::ForeignAggregate(_)
            )
    };
    match value {
        ConstantExpression::Value(value) => plain(value),
        ConstantExpression::Constant(id) => program
            .constants
            .get(id.0)
            .is_some_and(|constant| plain(&constant.value)),
        // A list literal: a keyed literal builds a map.
        ConstantExpression::Array(elements) => elements
            .iter()
            .all(|element| element.key.is_none() && writes_value(program, &element.value)),
        ConstantExpression::Grouped(value) | ConstantExpression::Not(value) => {
            writes_value(program, value)
        }
        ConstantExpression::Binary { left, right, .. } => {
            writes_value(program, left) && writes_value(program, right)
        }
    }
}

/// The PHP constant expression of a default, as the source writes it.
pub(super) fn write(context: &Context<'_>, value: &ConstantExpression) -> Emit<String> {
    Ok(match value {
        ConstantExpression::Value(value) => super::static_value(context, value)?,
        ConstantExpression::Constant(id) => context.constant(*id)?,
        ConstantExpression::Array(elements) => format!(
            "[{}]",
            elements
                .iter()
                .map(|element| write(context, &element.value))
                .collect::<Emit<Vec<_>>>()?
                .join(", ")
        ),
        ConstantExpression::Grouped(value) => format!("({})", write(context, value)?),
        ConstantExpression::Not(value) => format!("!({})", write(context, value)?),
        ConstantExpression::Binary {
            operator,
            left,
            right,
        } => format!(
            "(({}) {} ({}))",
            write(context, left)?,
            match operator {
                ConstantOperator::And => "&&",
                ConstantOperator::Or => "||",
                // PHP's `xor` binds below assignment; `!==` of two bools is
                // the same value.
                ConstantOperator::Xor | ConstantOperator::NotEqual => "!==",
                ConstantOperator::Coalesce => "??",
                ConstantOperator::Equal => "===",
            },
            write(context, right)?
        ),
    })
}
