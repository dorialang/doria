//! Property defaults written as constant expressions (Decision 0148,
//! Amendment: Readable Facts In MIR). A default is a constant expression
//! when it is made only of literals, named constants and enum cases, list
//! and keyed array literals of them, grouping, `!`, and `&&`, `||`, `xor`,
//! `??`, `==` and `!=`, and constant evaluation gives every node other than
//! an array literal a value. MIR lowering records the expression for
//! output that declares property defaults, and initializes the property
//! with each operator's value.

use crate::collections::{HashMap, HashSet};

use crate::ast::{BinaryOp, ClassMember, Expr, Item, Program, UnaryOp};
use crate::const_eval::{evaluate_constant_default, ConstValue};
use crate::source::Span;

use super::SemanticInfo;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConstantPropertyDefaults {
    /// The initializer of each instance property whose default is a
    /// constant expression.
    pub initializers: HashSet<Span>,
    /// The value of each node of those initializers other than an array
    /// literal.
    pub values: HashMap<Span, ConstValue>,
}

impl ConstantPropertyDefaults {
    /// The value of an operator node of a constant property default.
    pub fn operator_value(&self, expr: &crate::hir::Expr) -> Option<&ConstValue> {
        matches!(
            expr,
            crate::hir::Expr::Unary { .. } | crate::hir::Expr::Binary { .. }
        )
        .then(|| self.values.get(&expr.span()))
        .flatten()
    }
}

pub(super) fn collect(program: &Program, info: &SemanticInfo) -> ConstantPropertyDefaults {
    let mut defaults = ConstantPropertyDefaults::default();
    for item in &program.items {
        let Item::Class(class) = item else {
            continue;
        };
        for member in &class.members {
            let ClassMember::Property(property) = member else {
                continue;
            };
            let Some(initializer) = property
                .initializer
                .as_ref()
                .filter(|_| !property.is_static)
            else {
                continue;
            };
            let mut values = HashMap::default();
            if constant(initializer, &class.name, info, &mut values) {
                defaults.initializers.insert(initializer.span());
                defaults.values.extend(values);
            }
        }
    }
    defaults
}

fn constant(
    expr: &Expr,
    class: &str,
    info: &SemanticInfo,
    values: &mut HashMap<Span, ConstValue>,
) -> bool {
    let operands_constant = match expr {
        Expr::Array { elements, .. } => {
            return elements.iter().all(|element| {
                element
                    .key
                    .as_ref()
                    .is_none_or(|key| constant(key, class, info, values))
                    && constant(&element.value, class, info, values)
            });
        }
        Expr::Grouped { expr, .. }
        | Expr::Unary {
            op: UnaryOp::Not,
            expr,
            ..
        } => constant(expr, class, info, values),
        Expr::Binary {
            left,
            op:
                BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Xor
                | BinaryOp::Coalesce
                | BinaryOp::Equal
                | BinaryOp::NotEqual,
            right,
            ..
        } => constant(left, class, info, values) && constant(right, class, info, values),
        Expr::Identifier { .. }
        | Expr::StaticMember { .. }
        | Expr::String { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::Null { .. } => true,
        _ => false,
    };
    if !operands_constant {
        return false;
    }
    let Some(value) = info
        .expression_type(expr.span())
        .and_then(|ty| evaluate_constant_default(&info.const_evaluation, expr, ty, class))
    else {
        return false;
    };
    values.insert(expr.span(), value);
    true
}
