//! Which implementations a dynamic call can enter, given what its receiver
//! can hold.

use super::*;

pub(super) struct Dispatch {
    /// Whether the proof records the types of every value it follows.
    tracks_types: bool,
    /// Every table of an interface, in table order.
    implementers: HashMap<mir::InterfaceTypeId, Vec<usize>>,
    tables: HashMap<(mir::ImplementingType, mir::InterfaceTypeId), usize>,
    /// The constructed classes an object of each class can turn out to be.
    constructed: HashMap<ClassId, Vec<ClassId>>,
}

impl Dispatch {
    pub(super) fn of(program: &mir::Program, purpose: Purpose) -> Self {
        let mut dispatch = Self {
            tracks_types: purpose == Purpose::Writeback,
            implementers: HashMap::default(),
            tables: HashMap::default(),
            constructed: HashMap::default(),
        };
        for (index, table) in program.interface_vtables.iter().enumerate() {
            dispatch
                .implementers
                .entry(table.interface)
                .or_default()
                .push(index);
            dispatch
                .tables
                .insert((table.implementing_type, table.interface), index);
        }
        for class in program.classes.iter().filter(|class| class.constructed) {
            for ancestor in std::iter::once(&class.id).chain(&class.ancestors) {
                dispatch
                    .constructed
                    .entry(*ancestor)
                    .or_default()
                    .push(class.id);
            }
        }
        dispatch
    }

    /// The methods an interface call can enter. A receiver whose own type is
    /// not known reaches every implementation of the interface.
    pub(super) fn interface_entries(
        &self,
        program: &mir::Program,
        interface: mir::InterfaceTypeId,
        slot: usize,
        receiver: &HashSet<Option<mir::Type>>,
    ) -> Result<Vec<mir::FunctionId>, BackendError> {
        let known = self.receivers(receiver).and_then(|receivers| {
            let mut tables = receivers
                .into_iter()
                .map(|receiver| self.tables.get(&(receiver, interface)).copied())
                .collect::<Option<Vec<_>>>()?;
            tables.sort_unstable();
            tables.dedup();
            Some(tables)
        });
        let tables = match &known {
            Some(tables) => tables.as_slice(),
            None => self
                .implementers
                .get(&interface)
                .map_or(&[][..], Vec::as_slice),
        };
        tables
            .iter()
            .map(|table| {
                program.interface_vtables[*table]
                    .methods
                    .get(slot)
                    .copied()
                    .ok_or_else(|| malformed_mir("interface call has no method entry"))
            })
            .collect()
    }

    /// The methods a call of `callee` can enter, when it is a virtual method
    /// and every class its receiver can have is known.
    pub(super) fn virtual_entries(
        &self,
        program: &mir::Program,
        callee: &mir::Function,
        receiver: &HashSet<Option<mir::Type>>,
    ) -> Option<Vec<mir::FunctionId>> {
        let slot = callee.virtual_slot?;
        let family = callee.method.as_ref()?.virtual_family.as_ref()?;
        let mut entries = self
            .receivers(receiver)?
            .into_iter()
            .map(|receiver| {
                let mir::ImplementingType::Class(class) = receiver else {
                    return None;
                };
                program
                    .classes
                    .get(class.0)?
                    .virtual_methods
                    .get(slot as usize)
                    .filter(|entry| entry.family == *family)?
                    .implementation
            })
            .collect::<Option<Vec<_>>>()?;
        entries.sort_unstable();
        entries.dedup();
        Some(entries)
    }

    /// Every concrete type the receiver can have, or `None` when one of its
    /// types leaves that open. An absent receiver is never called.
    fn receivers(&self, types: &HashSet<Option<mir::Type>>) -> Option<Vec<mir::ImplementingType>> {
        if !self.tracks_types {
            return None;
        }
        let mut receivers = Vec::new();
        for ty in types.iter().flatten() {
            match ty.interface_implementing_type()? {
                mir::ImplementingType::Class(class) => receivers.extend(
                    self.constructed
                        .get(&class)?
                        .iter()
                        .copied()
                        .map(mir::ImplementingType::Class),
                ),
                other => receivers.push(other),
            }
        }
        (!receivers.is_empty()).then_some(receivers)
    }
}
