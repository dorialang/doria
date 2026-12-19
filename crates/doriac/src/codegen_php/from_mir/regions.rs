//! Byte storage, byte regions and typed array regions written as PHP.
//!
//! `Bytes` is an object of the shared runtime's `__DoriaBytes` class, fixed
//! length storage that checks every index. A byte region is an object of
//! `__DoriaByteRegion`: its source storage, held weakly as MIR's borrow
//! holds it, its offset and length, and its access. A typed array region
//! (Decision 0148 section 8) is an object of `__DoriaArrayRegion` over a
//! `T[]`, a PHP list. Both classes answer the same calls, so a region's
//! operations are written once. A region owns only its view, so copying or
//! dropping one leaves the storage alone.

use super::body::Walk;
use super::{malformed, Emit};
use crate::mir::{self, NullableRegionExpression, RegionExpression, Rvalue, Type};
use crate::source::Span;

impl Walk<'_, '_> {
    /// The source location arguments the byte runtime reports a panic at.
    pub(super) fn region_site(&self, span: Span) -> String {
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
                let source_type = source.ty();
                let source = self.rvalue(source)?;
                let offset = self.rvalue(offset)?;
                let length = self.rvalue(length)?;
                if kind.array.is_some() && matches!(source_type, Type::Collection(_)) {
                    // A writable region binds a PHP reference to the
                    // array's place; a readonly one holds the array, which
                    // nothing changes while it is borrowed.
                    self.context.uses_array_regions.set(true);
                    let method = if kind.is_writable() {
                        "ofWritable"
                    } else {
                        "of"
                    };
                    return Ok(format!(
                        "__DoriaArrayRegion::{method}({source}, {offset}, {length}, {})",
                        self.region_site(*span)
                    ));
                }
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
        if let Some(fields) = self.field_variables(region) {
            let index = self.rvalue(index)?;
            return Ok(format!(
                "__DoriaByteRegion::__doriaGet({}, {index}, {})",
                fields.join(", "),
                self.region_site(span)
            ));
        }
        let region = self.local(region)?;
        let index = self.rvalue(index)?;
        Ok(format!(
            "{region}->get({index}, {})",
            self.region_site(span)
        ))
    }

    pub(super) fn region_length(&self, region: mir::LocalId) -> Emit<String> {
        if let Some(fields) = self.field_variables(region) {
            return Ok(fields[2].clone());
        }
        Ok(format!("count({})", self.local(region)?))
    }

    /// `WritableByteRegion::copyFrom` between regions either held in their
    /// fields or read as fields.
    pub(super) fn copy_region_fields(
        &mut self,
        destination: &Rvalue,
        source: &Rvalue,
    ) -> Emit<String> {
        let mut fields = self.rvalue_fields(destination, None)?;
        fields.extend(self.rvalue_fields(source, None)?);
        Ok(format!(
            "__DoriaByteRegion::__doriaCopyBetween({})",
            fields.join(", ")
        ))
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
            } if self.fields.contains_key(region) => {
                let fields = self.field_variables(*region).unwrap_or_default();
                let index = self.rvalue(index)?;
                let value = self.rvalue(value)?;
                let line = format!(
                    "__DoriaByteRegion::__doriaSet({}, {index}, {value}, {});",
                    fields.join(", "),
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
            } if self.fields.contains_key(region) => {
                let fields = self.field_variables(*region).unwrap_or_default();
                let offset = self.rvalue(offset)?;
                let length = self.rvalue(length)?;
                let destination = self.rvalue(destination)?;
                let line = format!(
                    "__DoriaByteRegion::__doriaCopyWithin({}, {offset}, {length}, {destination}, {});",
                    fields.join(", "),
                    self.region_site(*span)
                );
                self.line(&line);
            }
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

/// The shared runtime's typed array region (Decision 0148 section 8): a
/// view of `length` elements of a `T[]` from `offset`. Formation out of
/// bounds panics with P1305 and an index out of bounds with P1310, as the
/// native runtime does. A writable region binds a PHP reference to the
/// array's place, so its writes reach the array; a readonly region holds
/// the array as a value, which nothing changes while the region lives.
pub(in crate::codegen_php) const ARRAY_REGION_RUNTIME: &str = r#"
final class __DoriaArrayRegion implements Countable
{
    private array $values;

    private function __construct(private readonly int $offset, private readonly int $length,
        private readonly bool $writable) {}

    private static function checkRegion(int $sourceLength, int $offset, int $length,
        int $start, int $end, string $callable): void
    {
        if ($offset < 0 || $length < 0 || $offset > $sourceLength || $length > $sourceLength - $offset) {
            __doria_panic("P1305", $start, $end, null, $callable,
                ["offset" => [1, $offset], "requestedLength" => [1, $length], "length" => [2, $sourceLength]]);
        }
    }

    public static function of(array $values, int $offset, int $length,
        int $start, int $end, string $callable): self
    {
        self::checkRegion(count($values), $offset, $length, $start, $end, $callable);
        $region = new self($offset, $length, false);
        $region->values = $values;
        return $region;
    }

    public static function ofWritable(array &$values, int $offset, int $length,
        int $start, int $end, string $callable): self
    {
        self::checkRegion(count($values), $offset, $length, $start, $end, $callable);
        $region = new self($offset, $length, true);
        $region->values = &$values;
        return $region;
    }

    public function count(): int { return $this->length; }

    public function getRegion(int $offset, int $length, int $start, int $end, string $callable): self
    {
        self::checkRegion($this->length, $offset, $length, $start, $end, $callable);
        $region = new self($this->offset + $offset, $length, false);
        $region->values = $this->values;
        return $region;
    }

    public function getWritableRegion(int $offset, int $length, int $start, int $end, string $callable): self
    {
        if (!$this->writable) { throw new LogicException("MIR region upgraded readonly access"); }
        self::checkRegion($this->length, $offset, $length, $start, $end, $callable);
        $region = new self($this->offset + $offset, $length, true);
        $region->values = &$this->values;
        return $region;
    }

    /** Copies the leading elements of `source`; the count copied. */
    public function copyFrom(self $source, int $start, int $end, string $callable): int
    {
        if (!$this->writable) { throw new LogicException("MIR region copy wrote through readonly access"); }
        $count = min($this->length, $source->length);
        $elements = array_slice($source->values, $source->offset, $count);
        foreach ($elements as $index => $value) { $this->values[$this->offset + $index] = $value; }
        return $count;
    }

    private function checkIndex(int $index, int $start, int $end, string $callable): void
    {
        if ($index < 0 || $index >= $this->length) {
            __doria_panic("P1310", $start, $end, null, $callable,
                ["index" => [1, $index], "length" => [2, $this->length]]);
        }
    }

    public function get(int $index, int $start, int $end, string $callable): mixed
    {
        $this->checkIndex($index, $start, $end, $callable);
        return $this->values[$this->offset + $index];
    }

    public function set(int $index, mixed $value, int $start, int $end, string $callable): void
    {
        if (!$this->writable) { throw new LogicException("MIR region wrote through readonly access"); }
        $this->checkIndex($index, $start, $end, $callable);
        $this->values[$this->offset + $index] = $value;
    }
}

"#;
