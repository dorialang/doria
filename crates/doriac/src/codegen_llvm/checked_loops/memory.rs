//! Which loads a loop's own stores can change.

use super::super::MemoryRegion;
use super::ir::{Opcode, Value, Writer};

/// The class code generation marked an access with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Class(MemoryRegion);

impl Class {
    pub(super) fn of(access: Value, writer: &Writer) -> Option<Self> {
        let name = access.memory_class(writer.memory_class_kind)?;
        MemoryRegion::named(std::str::from_utf8(name).ok()?).map(Self)
    }

    /// Only the runtime reads diagnostic frames, and the copy calls it only
    /// when a check fails.
    pub(super) fn is_diagnostic(self) -> bool {
        matches!(
            self.0,
            MemoryRegion::ActiveSite | MemoryRegion::DiagnosticFrame
        )
    }

    pub(super) fn is_active_site(self) -> bool {
        self.0 == MemoryRegion::ActiveSite
    }

    pub(super) fn is_collection_header(self) -> bool {
        self.0 == MemoryRegion::CollectionHeader
    }
}

/// Whether two accesses can touch the same memory.
pub(super) fn may_overlap(left: Option<Class>, right: Option<Class>) -> bool {
    let (Some(left), Some(right)) = (left, right) else {
        return true;
    };
    let within = |inner: Class, outer: Class| {
        std::iter::successors(Some(inner.0), |region| region.parent())
            .any(|region| region == outer.0)
    };
    within(left, right) || within(right, left)
}

/// The value an address is a fixed distance from.
pub(super) fn base(mut address: Value) -> Value {
    while address.block().is_some()
        && address.opcode() == Opcode::LLVMGetElementPtr
        && address
            .operands()
            .skip(1)
            .all(|index| index.constant().is_some())
    {
        address = address.operand(0);
    }
    address
}
