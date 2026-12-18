//! Places in PHP output from MIR. A borrow names the place it reads, and
//! PHP aliases a place with a reference: a writable argument lends the
//! place itself, and a borrow local binds a reference to it, so a write or
//! a replacement through the borrow reaches the place.

use super::body::Walk;
use super::{Context, Emit};
use crate::class_layout::PropertyId;
use crate::mir::{self, ElementPlace, LocalId, Rvalue, StaticId};
use crate::native_closure_abi::{direct_borrow_home_place, BorrowHomePlace, BorrowHomeProjection};

/// The place a value reads where it is stored.
pub(super) enum Place<'a> {
    Local(LocalId),
    Property(LocalId, PropertyId),
    Static(StaticId),
    Element(ElementPlace<'a>),
    SharedPayload(LocalId),
    /// A call that returns a writable borrow, which PHP returns as a
    /// reference to the borrowed place.
    BorrowingCall,
}

/// The place `value` reads, if it reads one.
pub(super) fn place_of(value: &Rvalue) -> Option<Place<'_>> {
    if let Some(local) = value.direct_place_local() {
        return Some(Place::Local(local));
    }
    match direct_borrow_home_place(value) {
        Some(BorrowHomePlace::Static(id)) => return Some(Place::Static(id)),
        Some(BorrowHomePlace::Property { object, property }) => {
            return Some(Place::Property(object, property))
        }
        Some(BorrowHomePlace::Local {
            local,
            projection: BorrowHomeProjection::Direct,
        }) => return Some(Place::Local(local)),
        _ => {}
    }
    if let Some((object, property)) = value.property_place() {
        return Some(Place::Property(object, property));
    }
    if let Some(element) = value.collection_element_place() {
        return Some(Place::Element(element));
    }
    match value {
        Rvalue::Collection(mir::CollectionExpression::SharedAccessPayload { access, .. })
        | Rvalue::NullableCollection(mir::NullableCollectionExpression::Collection(
            mir::CollectionExpression::SharedAccessPayload { access, .. },
        )) => return Some(Place::SharedPayload(*access)),
        _ => {}
    }
    let borrows = value.returned_borrow();
    (borrows.is_some_and(|borrow| borrow.writable) && value.ty().has_move_ownership())
        .then_some(Place::BorrowingCall)
}

impl Context<'_> {
    /// Whether a callable with this contract returns a PHP reference: it
    /// returns a writable borrow, so its caller reaches the borrowed place
    /// only through a reference to it.
    pub(super) fn returns_place(
        return_borrow: Option<mir::ReturnBorrow>,
        return_type: mir::ReturnType,
    ) -> bool {
        return_borrow.is_some_and(|borrow| borrow.writable)
            && matches!(return_type, mir::ReturnType::Value(ty) if ty.has_move_ownership())
    }
}

impl Walk<'_, '_> {
    /// The PHP place `value` reads, which a reference can bind.
    pub(super) fn place(&mut self, value: &Rvalue) -> Emit<Option<String>> {
        Ok(Some(match place_of(value) {
            None => return Ok(None),
            Some(Place::Local(local)) => self.local(local)?,
            Some(Place::Property(object, property)) => self.property(object, property)?,
            Some(Place::Static(id)) => self.context.static_property(id)?,
            Some(Place::Element(element)) => self.element_place(
                element.collection,
                element.index,
                element.positional,
                element.index_span,
            )?,
            Some(Place::SharedPayload(access)) => {
                let handle = self.local(access)?;
                self.shared_payload(&handle, false)
            }
            Some(Place::BorrowingCall) => {
                self.binding_reference(true, |walk| walk.rvalue(value))?
            }
        }))
    }
}
