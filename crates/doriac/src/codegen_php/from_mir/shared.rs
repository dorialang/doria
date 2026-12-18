//! Shared references written as handles on one shared control block.
//!
//! A `SharedReference<T>` or `WritableSharedReference<T>` value is a
//! handle on the payload's control block, which counts its strong and weak
//! handles and its active accesses. A weak handle names the block without
//! keeping the payload, and an access handle is the lease that reads or
//! writes it. Dropping a handle releases its count once; the last strong
//! handle drops the payload.

use super::body::Walk;
use super::Emit;
use crate::class_layout::PropertyId;
use crate::mir::{
    self, FunctionId, LocalId, NullableCollectionAccess, NullableSharedReferenceAccessExpression,
    NullableSharedReferenceExpression, NullableWeakReferenceExpression,
    NullableWritableSharedReferenceExpression, NullableWritableWeakReferenceExpression, Rvalue,
    SharedReferenceAccessExpression, SharedReferenceExpression, WeakReferenceExpression,
    WritableSharedReferenceExpression, WritableWeakReferenceExpression,
};
use crate::source::Span;

/// The runtime's handle kinds: a readonly owner and its weak handle, a
/// writable owner and its weak handle, and a readonly and a writable access.
const READONLY_OWNER: u8 = 0;
const WRITABLE_OWNER: u8 = 2;

/// The forms every handle expression shares.
enum Source<'e> {
    Local(LocalId, bool),
    Property(LocalId, PropertyId),
    Call(FunctionId, &'e [Rvalue], Span),
    Index {
        collection: LocalId,
        index: &'e Rvalue,
        positional: bool,
        remove: bool,
        span: Span,
    },
    Get {
        collection: LocalId,
        key: &'e Rvalue,
        access: NullableCollectionAccess,
        span: Span,
    },
}

impl Walk<'_, '_> {
    fn handle_source(&mut self, source: Source<'_>) -> Emit<String> {
        match source {
            Source::Local(local, transfer) => self.operand_local(local, transfer),
            Source::Property(object, property) => self.property(object, property),
            Source::Call(function, args, span) => self.call(function, args, span),
            Source::Index {
                collection,
                index,
                positional,
                remove,
                span,
            } => self.element(collection, index, positional, remove, span),
            Source::Get {
                collection,
                key,
                access,
                span,
            } => self.optional_element(collection, key, access, span),
        }
    }

    /// A new handle's runtime site arguments: a count that would overflow
    /// panics at the operation that retains it.
    fn handle_site(&self) -> String {
        format!("0, 0, {}", self.callable)
    }

    fn new_owner(&mut self, value: &Rvalue, kind: u8) -> Emit<String> {
        let value = self.rvalue(value)?;
        Ok(format!(
            "new __DoriaSharedHandle(new __DoriaSharedControl({value}), {kind})"
        ))
    }

    pub(super) fn shared_reference(&mut self, value: &SharedReferenceExpression) -> Emit<String> {
        use SharedReferenceExpression as E;
        match value {
            E::New { value, .. } => self.new_owner(value, READONLY_OWNER),
            E::Local {
                local, transfer, ..
            }
            | E::NullableLocalAssumeNonNull {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::Share { value, .. } => {
                let value = self.shared_reference(value)?;
                Ok(format!("{value}->share({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_shared_reference(left)?;
                let right = self.shared_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
        }
    }

    pub(super) fn writable_shared_reference(
        &mut self,
        value: &WritableSharedReferenceExpression,
    ) -> Emit<String> {
        use WritableSharedReferenceExpression as E;
        match value {
            E::New { value, .. } => self.new_owner(value, WRITABLE_OWNER),
            E::Local {
                local, transfer, ..
            }
            | E::NullableLocalAssumeNonNull {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::Share { value, .. } => {
                let value = self.writable_shared_reference(value)?;
                Ok(format!("{value}->share({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_writable_shared_reference(left)?;
                let right = self.writable_shared_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
        }
    }

    pub(super) fn weak_reference(&mut self, value: &WeakReferenceExpression) -> Emit<String> {
        use WeakReferenceExpression as E;
        match value {
            E::Local {
                local, transfer, ..
            }
            | E::NullableLocalAssumeNonNull {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::Create { value, .. } => {
                let value = self.shared_reference(value)?;
                Ok(format!("{value}->weak({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_weak_reference(left)?;
                let right = self.weak_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
        }
    }

    pub(super) fn writable_weak_reference(
        &mut self,
        value: &WritableWeakReferenceExpression,
    ) -> Emit<String> {
        use WritableWeakReferenceExpression as E;
        match value {
            E::Local {
                local, transfer, ..
            }
            | E::NullableLocalAssumeNonNull {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::Create { value, .. } => {
                let value = self.writable_shared_reference(value)?;
                Ok(format!("{value}->weak({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_writable_weak_reference(left)?;
                let right = self.writable_weak_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
        }
    }

    pub(super) fn nullable_shared_reference(
        &mut self,
        value: &NullableSharedReferenceExpression,
    ) -> Emit<String> {
        use NullableSharedReferenceExpression as E;
        match value {
            E::Null(_) => Ok("null".into()),
            E::Shared(value) => self.shared_reference(value),
            E::Local {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::Acquire { value, .. } => {
                let value = self.weak_reference(value)?;
                Ok(format!("{value}->acquire({})", self.handle_site()))
            }
            E::NullSafeShare { value, .. } => {
                let value = self.nullable_shared_reference(value)?;
                Ok(format!("{value}?->share({})", self.handle_site()))
            }
            E::NullSafeAcquire { value, .. } => {
                let value = self.nullable_weak_reference(value)?;
                Ok(format!("{value}?->acquire({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_shared_reference(left)?;
                let right = self.nullable_shared_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.handle_source(Source::Get {
                collection: *collection,
                key,
                access: *access,
                span: *index_span,
            }),
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
        }
    }

    pub(super) fn nullable_writable_shared_reference(
        &mut self,
        value: &NullableWritableSharedReferenceExpression,
    ) -> Emit<String> {
        use NullableWritableSharedReferenceExpression as E;
        match value {
            E::Null(_) => Ok("null".into()),
            E::Strong(value) => self.writable_shared_reference(value),
            E::Local {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::Acquire { value, .. } => {
                let value = self.writable_weak_reference(value)?;
                Ok(format!("{value}->acquire({})", self.handle_site()))
            }
            E::NullSafeShare { value, .. } => {
                let value = self.nullable_writable_shared_reference(value)?;
                Ok(format!("{value}?->share({})", self.handle_site()))
            }
            E::NullSafeAcquire { value, .. } => {
                let value = self.nullable_writable_weak_reference(value)?;
                Ok(format!("{value}?->acquire({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_writable_shared_reference(left)?;
                let right = self.nullable_writable_shared_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.handle_source(Source::Get {
                collection: *collection,
                key,
                access: *access,
                span: *index_span,
            }),
        }
    }

    pub(super) fn nullable_weak_reference(
        &mut self,
        value: &NullableWeakReferenceExpression,
    ) -> Emit<String> {
        use NullableWeakReferenceExpression as E;
        match value {
            E::Null(_) => Ok("null".into()),
            E::Weak(value) => self.weak_reference(value),
            E::Local {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::NullSafeCreate { value, .. } => {
                let value = self.nullable_shared_reference(value)?;
                Ok(format!("{value}?->weak({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_weak_reference(left)?;
                let right = self.nullable_weak_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.handle_source(Source::Get {
                collection: *collection,
                key,
                access: *access,
                span: *index_span,
            }),
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
        }
    }

    pub(super) fn nullable_writable_weak_reference(
        &mut self,
        value: &NullableWritableWeakReferenceExpression,
    ) -> Emit<String> {
        use NullableWritableWeakReferenceExpression as E;
        match value {
            E::Null(_) => Ok("null".into()),
            E::Weak(value) => self.writable_weak_reference(value),
            E::Local {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::NullSafeCreate { value, .. } => {
                let value = self.nullable_writable_shared_reference(value)?;
                Ok(format!("{value}?->weak({})", self.handle_site()))
            }
            E::Coalesce { left, right, .. } => {
                let left = self.nullable_writable_weak_reference(left)?;
                let right = self.nullable_writable_weak_reference(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            E::DictionaryGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.handle_source(Source::Get {
                collection: *collection,
                key,
                access: *access,
                span: *index_span,
            }),
        }
    }

    /// An access acquired at `span`: acquiring one that conflicts with an
    /// active access panics there.
    fn acquire_access(&self, owner: &str, null_safe: bool, writable: bool, span: Span) -> String {
        format!(
            "{owner}{}access({writable}, {}, {}, {})",
            if null_safe { "?->" } else { "->" },
            self.location(span, span.start),
            self.location(span, span.end),
            self.callable
        )
    }

    pub(super) fn shared_access(
        &mut self,
        value: &SharedReferenceAccessExpression,
    ) -> Emit<String> {
        use SharedReferenceAccessExpression as E;
        match value {
            E::Local {
                local, transfer, ..
            }
            | E::NullableLocalAssumeNonNull {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::Acquire {
                value,
                writable,
                span,
                ..
            } => {
                let owner = self.writable_shared_reference(value)?;
                Ok(self.acquire_access(&owner, false, *writable, *span))
            }
        }
    }

    pub(super) fn nullable_shared_access(
        &mut self,
        value: &NullableSharedReferenceAccessExpression,
    ) -> Emit<String> {
        use NullableSharedReferenceAccessExpression as E;
        match value {
            E::Null { .. } => Ok("null".into()),
            E::Access(value) => self.shared_access(value),
            E::Local {
                local, transfer, ..
            } => self.handle_source(Source::Local(*local, *transfer)),
            E::Property {
                object, property, ..
            } => self.handle_source(Source::Property(*object, *property)),
            E::CollectionIndex {
                index_span,
                collection,
                index,
                positional,
                remove,
                ..
            } => self.handle_source(Source::Index {
                collection: *collection,
                index,
                positional: *positional,
                remove: *remove,
                span: *index_span,
            }),
            E::CollectionGet {
                index_span,
                collection,
                key,
                access,
                ..
            } => self.handle_source(Source::Get {
                collection: *collection,
                key,
                access: *access,
                span: *index_span,
            }),
            E::Call {
                function,
                args,
                span,
                ..
            } => self.handle_source(Source::Call(*function, args, *span)),
            E::NullSafeAcquire {
                value,
                writable,
                span,
                ..
            } => {
                let owner = self.nullable_writable_shared_reference(value)?;
                Ok(self.acquire_access(&owner, true, *writable, *span))
            }
        }
    }

    /// The payload a handle reads: the method returns the payload by
    /// reference, so a writable borrow of a collection payload binds to it.
    pub(super) fn shared_payload(&self, handle: &str, null_safe: bool) -> String {
        format!("{handle}{}payload()", if null_safe { "?->" } else { "->" })
    }

    /// Drops a handle local: it releases its count once.
    pub(super) fn drop_handle(&mut self, local: LocalId) -> Emit<()> {
        let local = self.local(local)?;
        self.line(&format!("__doria_drop_value({local});"));
        Ok(())
    }
}

/// Whether `ty` is a handle on a shared control block.
pub(super) fn is_handle(ty: &mir::Type) -> bool {
    ty.shared_payload().is_some()
}
