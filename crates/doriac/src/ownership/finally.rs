//! Checks a `finally` block for every way into it.
//!
//! Normal completion, `return`, `break`, `continue` and every place that
//! raises an Error each enter the block on their own, because what they own
//! can differ afterwards. Most of them arrive in the same state, apart from
//! the value they carry through the block: the Error or the result. Those
//! pass through one check, so blocks inside each other do not multiply it.

use super::*;

/// The ways that enter the block in one state.
struct Entry {
    /// The state without what its ways carry.
    state: Scopes,
    /// Each way by its position, with what it carries.
    ways: Vec<(usize, cleanup::Carried)>,
}

impl Checker<'_> {
    /// Checks `finally` after a statement that completes as `flow` says, and
    /// normally in `scopes`. `exits` keeps the Errors that go on outward once
    /// the block completes.
    pub(super) fn apply_finally(
        &mut self,
        finally: &ast::Block,
        scopes: &mut Scopes,
        mut flow: Flow,
        exits: &mut Vec<ExceptionalExit>,
        return_move_type: bool,
    ) -> Flow {
        for exit in exits.iter_mut() {
            exit.scopes.1.put(
                cleanup::Slot::PendingError(exit.site),
                exit.values.clone(),
                0,
            );
        }
        let ways = exits
            .iter_mut()
            .map(|exit| &mut exit.scopes)
            .chain(flow.falls_through.then_some(scopes))
            .chain(&mut flow.backedges)
            .chain(&mut flow.breaks)
            .chain(&mut flow.returns)
            .chain(&mut flow.yields)
            .collect();
        let (completed, mut result) = self.check_finally(finally, ways, return_move_type);

        let mut completed = completed.into_iter();
        let mut completes = || completed.next().expect("every way was checked");
        exits.retain_mut(|exit| {
            exit.values = exit.scopes.1.take(&cleanup::Slot::PendingError(exit.site));
            completes()
        });
        result.falls_through = flow.falls_through && completes();
        for (ways, results) in [
            (flow.backedges, &mut result.backedges),
            (flow.breaks, &mut result.breaks),
            (flow.returns, &mut result.returns),
            (flow.yields, &mut result.yields),
        ] {
            results.extend(ways.into_iter().filter(|_| completes()));
        }
        result
    }

    /// Takes every way through the block. Returns which of them complete it,
    /// and how the block itself leaves the statement.
    fn check_finally(
        &mut self,
        finally: &ast::Block,
        mut ways: Vec<&mut Scopes>,
        return_move_type: bool,
    ) -> (Vec<bool>, Flow) {
        let mut entries = Vec::<Entry>::new();
        for (way, state) in ways.iter_mut().enumerate() {
            let carried = state.1.take_carried();
            match entries.iter_mut().find(|entry| entry.state == **state) {
                Some(entry) => entry.ways.push((way, carried)),
                None => entries.push(Entry {
                    state: state.clone(),
                    ways: vec![(way, carried)],
                }),
            }
        }

        let diagnostics_before = self.diagnostics.len();
        let mut completed = vec![false; ways.len()];
        let mut leaves = Flow::stops();
        for Entry {
            mut state,
            ways: entered,
        } in entries
        {
            for (_, carried) in &entered {
                state.1.carry(carried);
            }
            let mut flow = self.check_block(finally, &mut state, return_move_type, true);
            self.cleanup_superseded_control_exit(&mut flow, finally.span);
            state.1.take_carried();
            for (way, carried) in entered {
                completed[way] = flow.falls_through;
                *ways[way] = state.clone();
                ways[way].1.carry(&carried);
            }
            leaves.backedges.append(&mut flow.backedges);
            leaves.breaks.append(&mut flow.breaks);
            leaves.returns.append(&mut flow.returns);
            leaves.yields.append(&mut flow.yields);
        }
        self.deduplicate_diagnostics_from(diagnostics_before);
        (completed, leaves)
    }
}
