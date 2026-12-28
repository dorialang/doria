//! What a change of a collection reads from the place it changes.
//!
//! `$this->items->add($this->items->count)` computes its argument first and
//! then changes the list. The collection inside an object is changed through a
//! view of that object, so an operand that reads the same place is computed
//! and kept before the view exists.

use super::*;

/// A variable or `$this`, and the stored properties that lead from it to a
/// place. An element stands for its whole collection.
struct StoredPath<'e> {
    root: &'e hir::Expr,
    properties: Vec<&'e str>,
    /// Each collection that is indexed on the way, with its index, in the
    /// order in which they are evaluated.
    indexes: Vec<(&'e hir::Expr, &'e hir::Expr)>,
}

impl<'e> StoredPath<'e> {
    fn of(expr: &'e hir::Expr, context: &LoweringContext) -> Option<Self> {
        let expr = unparenthesized_place(expr, context);
        match expr {
            hir::Expr::Variable { .. } | hir::Expr::This { .. } => Some(Self {
                root: expr,
                properties: Vec::new(),
                indexes: Vec::new(),
            }),
            hir::Expr::PropertyAccess {
                object,
                property,
                null_safe: false,
                take: false,
                span,
            } if !context
                .semantic_info
                .property_accessor_calls
                .contains_key(span) =>
            {
                let mut path = Self::of(object, context)?;
                path.properties.push(property);
                Some(path)
            }
            hir::Expr::Index {
                collection, index, ..
            } => {
                let mut path = Self::of(collection, context)?;
                path.indexes.push((collection, index));
                Some(path)
            }
            _ => None,
        }
    }

    fn root_name(&self) -> &'e str {
        match self.root {
            hir::Expr::Variable { name, .. } => name,
            _ => "this",
        }
    }

    /// A variable that a test narrowed is read through a view of its own, so
    /// every use of it meets the view the change needs.
    fn root_is_narrowed(&self, context: &LoweringContext) -> bool {
        let hir::Expr::Variable { name, span } = self.root else {
            return false;
        };
        context.lookup_local(name, *span).is_ok_and(|local| {
            matches!(context.expression_type(self.root), Ok(ty @ mir::Type::Class(_)) if ty != context.local_type(local))
        })
    }

    /// Whether evaluating `expr` reads this place, a place that holds it or a
    /// place inside it.
    fn is_read_by(&self, expr: &hir::Expr, narrowed: bool, context: &LoweringContext) -> bool {
        if let Some(read) = StoredPath::of(expr, context) {
            let shared = self.properties.len().min(read.properties.len());
            return (self.root_name() == read.root_name()
                && (narrowed || self.properties[..shared] == read.properties[..shared]))
                || (read.indexes.iter())
                    .any(|(_, index)| self.is_read_by(index, narrowed, context));
        }
        let mut reads = matches!(expr, hir::Expr::When(_));
        for_each_operand(expr, &mut |operand| {
            reads = reads || self.is_read_by(operand, narrowed, context);
        });
        reads
    }
}

/// Computes the operands of a change of the collection at `place` when one of
/// them, or an index on the way to the collection, reads what is changed.
fn compute_first(
    place: &hir::Expr,
    operands: &[(&hir::Expr, mir::Type)],
    context: &mut LoweringContext,
) -> DiagnosticResult<()> {
    let place = unparenthesized_place(place, context);
    if context
        .materialized_collection_places
        .contains_key(&place.span())
    {
        return Ok(());
    }
    let Some(path) = StoredPath::of(place, context) else {
        return Ok(());
    };
    let narrowed = path.root_is_narrowed(context);
    if path.properties.is_empty() && path.indexes.is_empty() && !narrowed {
        // The collection is the variable, and needs no view.
        return Ok(());
    }
    let reads = (path.indexes.iter().map(|(_, index)| *index))
        .chain(operands.iter().map(|(operand, _)| *operand))
        .any(|operand| path.is_read_by(operand, narrowed, context));
    if !reads {
        return Ok(());
    }
    for (collection, index) in &path.indexes {
        if let Some(ty) = index_type(collection, context)? {
            compute(index, ty, context)?;
        }
    }
    for (operand, ty) in operands {
        compute(operand, *ty, context)?;
    }
    Ok(())
}

fn compute(
    operand: &hir::Expr,
    ty: mir::Type,
    context: &mut LoweringContext,
) -> DiagnosticResult<()> {
    if context.computed_operands.contains_key(&operand.span()) {
        return Ok(());
    }
    let value = lower_rvalue_as_expected(operand, ty, context)?;
    let (local, _) = core_value::materialize_value(value, context);
    context.computed_operands.insert(operand.span(), local);
    Ok(())
}

/// The value of an operand that was computed before the change began.
pub(super) fn computed(
    operand: &hir::Expr,
    expected: mir::Type,
    transfer: bool,
    context: &mut LoweringContext,
) -> Option<mir::Rvalue> {
    let local = *context.computed_operands.get(&operand.span())?;
    if context.local_type(local) != expected {
        return None;
    }
    context.computed_operands.remove(&operand.span());
    Some(read_local_as_rvalue(local, expected, transfer))
}

fn index_type(
    collection: &hir::Expr,
    context: &mut LoweringContext,
) -> DiagnosticResult<Option<mir::Type>> {
    let Some(collection) = context.expression_type(collection)?.element_collection() else {
        return Ok(None);
    };
    Ok(Some(context.collection_type(collection).key.unwrap_or(
        mir::Type::Scalar(mir::ScalarType::Integer(IntegerType::Int64)),
    )))
}

/// Prepares a write to `collection[index]`.
pub(super) fn before_element_write(
    collection: &hir::Expr,
    index: &hir::Expr,
    context: &mut LoweringContext,
) -> DiagnosticResult<()> {
    match index_type(collection, context)? {
        Some(ty) => compute_first(collection, &[(index, ty)], context),
        None => Ok(()),
    }
}

/// Prepares a call of `method` on the collection `receiver` when it changes
/// the collection.
pub(super) fn before_method(
    receiver: &hir::Expr,
    method: &str,
    args: &[hir::Argument],
    context: &mut LoweringContext,
) -> DiagnosticResult<()> {
    if !collection_method_mutates(method) {
        return Ok(());
    }
    let Ok(mir::Type::Collection(collection)) = context.expression_type(receiver) else {
        return Ok(());
    };
    let info = context.collection_type(collection);
    let int = mir::Type::Scalar(mir::ScalarType::Integer(IntegerType::Int64));
    let types = match (method, info.key) {
        ("removeAt", _) => vec![int],
        ("insertAt", _) => vec![int, info.value],
        ("set", Some(key)) => vec![key, info.value],
        ("remove", Some(key)) => vec![key],
        _ => vec![info.value],
    };
    let operands: Vec<_> = argument_values(args).into_iter().zip(types).collect();
    compute_first(receiver, &operands, context)
}
