//! Temporaries that only name a stored string for as long as they live.
//!
//! Lowering gives an argument a temporary so that a later argument cannot
//! change it. When nothing that runs before the temporary is dropped can
//! replace the string, the temporary needs no reference of its own. A backend
//! then acquires none, and releases none at a drop or at the end of the function.

use super::*;

pub(super) fn borrowed_strings(function: &mir::Function) -> HashSet<mir::LocalId> {
    let mut assigned: HashMap<mir::LocalId, (mir::BlockId, usize)> = HashMap::default();
    let mut drops: HashMap<mir::LocalId, usize> = HashMap::default();
    for block in &function.blocks {
        for (at, statement) in block.statements.iter().enumerate() {
            match statement {
                mir::Statement::AssignLocal {
                    target,
                    value: mir::Rvalue::String(value),
                } if value.is_stored() && is_string_temporary(function, *target) => {
                    assigned.insert(*target, (block.id, at));
                }
                mir::Statement::DropString { local } => *drops.entry(*local).or_default() += 1,
                _ => {}
            }
        }
    }
    if assigned.is_empty() {
        return HashSet::default();
    }
    let mut writers: HashMap<mir::LocalId, usize> = HashMap::default();
    for block in &function.blocks {
        optimization::for_each_assigned_local(block, |local| {
            *writers.entry(local).or_default() += 1;
        });
    }
    let mut entries = vec![0usize; function.blocks.len()];
    for block in &function.blocks {
        for next in analysis_terminator_targets(&block.terminator, false) {
            entries[next.0] += 1;
        }
    }
    assigned
        .into_iter()
        .filter(|(local, place)| {
            writers.get(local) == Some(&1)
                && drops.contains_key(local)
                && drops.get(local).copied()
                    == drops_after_harmless_code(function, *local, *place, &entries)
        })
        .map(|(local, _)| local)
        .collect()
}

fn is_string_temporary(function: &mir::Function, local: mir::LocalId) -> bool {
    let index = local.0;
    function.locals.get(index).is_some_and(|local| {
        local.ty == mir::Type::String
            && local.synthetic
            && local.binding.is_none()
            && index >= function.params.len()
    })
}

/// How many drops of `temporary` the paths from its assignment reach, or
/// `None` when something on the way could replace the string it names or give
/// the temporary another value.
fn drops_after_harmless_code(
    function: &mir::Function,
    temporary: mir::LocalId,
    (block, at): (mir::BlockId, usize),
    entries: &[usize],
) -> Option<usize> {
    let mir::Statement::AssignLocal {
        value: mir::Rvalue::String(source),
        ..
    } = &function.blocks[block.0].statements[at]
    else {
        return None;
    };
    let source = match source {
        mir::StringExpression::Local(local)
        | mir::StringExpression::NullableLocalAssumeNonNull(local) => Some(*local),
        _ => None,
    };
    let harmless = |statement: &mir::Statement| match statement {
        mir::Statement::SetDiagnosticSite { .. } => true,
        // Another holder of the same string keeps its own reference.
        mir::Statement::DropString { local } => Some(*local) != source,
        mir::Statement::AssignLocal { target, value } => {
            *target != temporary
                && Some(*target) != source
                && value.keeps_stored_strings()
                && (is_string_temporary(function, *target)
                    || matches!(
                        function.locals[target.0].ty,
                        mir::Type::Scalar(
                            mir::ScalarType::Integer(_)
                                | mir::ScalarType::Float(_)
                                | mir::ScalarType::Bool
                        )
                    ))
        }
        _ => false,
    };
    let is_drop = |statement: &mir::Statement| matches!(statement, mir::Statement::DropString { local } if *local == temporary);
    let mut entered: HashMap<mir::BlockId, usize> = HashMap::default();
    let mut open = vec![(block, at + 1)];
    let mut drops = 0;
    while let Some((id, first)) = open.pop() {
        let body = &function.blocks[id.0];
        let rest = &body.statements[first..];
        let end = rest.iter().position(is_drop);
        if !rest[..end.unwrap_or(rest.len())].iter().all(harmless) {
            return None;
        }
        if end.is_some() {
            drops += 1;
            continue;
        }
        match &body.terminator {
            mir::Terminator::Jump(_) => {}
            mir::Terminator::Branch { condition, .. } if condition.keeps_stored_strings() => {}
            _ => return None,
        }
        for next in analysis_terminator_targets(&body.terminator, false) {
            let edges = entered.entry(next).or_default();
            *edges += 1;
            if *edges == 1 {
                open.push((next, 0));
            }
        }
    }
    // A block that other code also enters could see another value.
    entered
        .iter()
        .all(|(next, edges)| *next != block && entries[next.0] == *edges)
        .then_some(drops)
}
