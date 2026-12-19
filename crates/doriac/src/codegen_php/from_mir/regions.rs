//! Byte storage and byte regions written as PHP.
//!
//! `Bytes` is an object of the shared runtime's `__DoriaBytes` class, fixed
//! length storage that checks every index. A byte region is an object of
//! `__DoriaByteRegion`: its source storage, held weakly as MIR's borrow
//! holds it, its offset and length, and its access. A region owns only its
//! view, so copying or dropping one leaves the storage alone.

use super::body::Walk;
use super::{malformed, Emit};
use crate::mir::{self, NullableRegionExpression, RegionExpression, Rvalue, Type};
use crate::source::Span;

impl Walk<'_, '_> {
    /// The source location arguments the byte runtime reports a panic at.
    fn region_site(&self, span: Span) -> String {
        format!(
            "{}, {}, {}",
            self.location(span, span.start),
            self.location(span, span.end),
            self.callable
        )
    }

    pub(super) fn byte_region(&mut self, value: &RegionExpression) -> Emit<String> {
        match value {
            RegionExpression::Region {
                kind,
                source,
                offset,
                length,
                span,
            } => {
                if kind.array.is_some() {
                    return super::rejections::array_region(*span);
                }
                let source_type = source.ty();
                let source = self.rvalue(source)?;
                let offset = self.rvalue(offset)?;
                let length = self.rvalue(length)?;
                if matches!(source_type, Type::String | Type::NullableString) {
                    // Text is readonly: checking gives it no writable region.
                    if kind.is_writable() {
                        return malformed("a writable region views text");
                    }
                    return Ok(format!(
                        "__DoriaByteRegion::fromText({source}, {offset}, {length}, {})",
                        self.region_site(*span)
                    ));
                }
                let method = if kind.is_writable() {
                    "getWritableRegion"
                } else {
                    "getRegion"
                };
                Ok(format!(
                    "{source}->{method}({offset}, {length}, {})",
                    self.region_site(*span)
                ))
            }
            RegionExpression::Local {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            RegionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            RegionExpression::AssumePresent { value, .. } => self.nullable_region(value),
            RegionExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_region(left)?;
                let right = self.byte_region(right)?;
                Ok(format!("({left} ?? {right})"))
            }
            RegionExpression::CollectionIndex {
                collection,
                index,
                index_span,
                positional,
                remove,
                ..
            } => self.element(*collection, index, *positional, *remove, *index_span),
            RegionExpression::Foreign { .. } => {
                super::rejections::foreign_code(self.function.source_span)
            }
        }
    }

    pub(super) fn nullable_region(&mut self, value: &NullableRegionExpression) -> Emit<String> {
        match value {
            NullableRegionExpression::Null { .. } => Ok("null".into()),
            NullableRegionExpression::Present(value) => self.byte_region(value),
            NullableRegionExpression::Local {
                local, transfer, ..
            } => self.operand_local(*local, *transfer),
            NullableRegionExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            NullableRegionExpression::CollectionIndex {
                collection,
                index,
                index_span,
                positional,
                remove,
                ..
            } => self.element(*collection, index, *positional, *remove, *index_span),
            NullableRegionExpression::CollectionGet {
                collection,
                key,
                index_span,
                access,
                ..
            } => self.optional_element(*collection, key, *access, *index_span),
        }
    }

    /// The byte at `index` of the region `region`.
    pub(super) fn region_index(
        &mut self,
        region: mir::LocalId,
        index: &Rvalue,
        span: Span,
    ) -> Emit<String> {
        let region = self.local(region)?;
        let index = self.rvalue(index)?;
        Ok(format!(
            "{region}->get({index}, {})",
            self.region_site(span)
        ))
    }

    pub(super) fn region_length(&self, region: mir::LocalId) -> Emit<String> {
        Ok(format!("count({})", self.local(region)?))
    }

    /// `WritableByteRegion::copyFrom`: the count of bytes copied.
    pub(super) fn copy_region(
        &mut self,
        destination: &Rvalue,
        source: &Rvalue,
        span: Span,
    ) -> Emit<String> {
        let destination = self.rvalue(destination)?;
        let source = self.rvalue(source)?;
        Ok(format!(
            "{destination}->copyFrom({source}, {})",
            self.region_site(span)
        ))
    }

    pub(super) fn region_statement(&mut self, statement: &mir::Statement) -> Emit<()> {
        match statement {
            mir::Statement::AssignRegionIndex {
                region,
                index,
                value,
                index_span,
            } => {
                let region = self.local(*region)?;
                let index = self.rvalue(index)?;
                let value = self.rvalue(value)?;
                let line = format!(
                    "{region}->set({index}, {value}, {});",
                    self.region_site(*index_span)
                );
                self.line(&line);
            }
            mir::Statement::CopyWithinByteRegion {
                region,
                offset,
                length,
                destination,
                span,
            } => {
                let region = self.local(*region)?;
                let offset = self.rvalue(offset)?;
                let length = self.rvalue(length)?;
                let destination = self.rvalue(destination)?;
                let line = format!(
                    "{region}->copyWithin({offset}, {length}, {destination}, {});",
                    self.region_site(*span)
                );
                self.line(&line);
            }
            _ => return super::malformed("not a region statement"),
        }
        Ok(())
    }

    /// `Bytes` storage of `length` zero bytes.
    pub(super) fn bytes_allocate(
        &mut self,
        length: &mir::IntegerExpression,
        span: Span,
    ) -> Emit<String> {
        let length = self.integer(length)?;
        Ok(format!(
            "__DoriaBytes::allocate({length}, {})",
            self.region_site(span)
        ))
    }
}
