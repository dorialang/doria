//! Foreign structs and unions, foreign strings and handles written as PHP
//! (Decision 0148 sections 6, 9, 11 and 23; amendment of 2026-12-18).
//!
//! A foreign struct or union is a PHP string of its bytes in the target's
//! C layout (`codegen_php::c_layout`), so a copy is a copy of the bytes. A
//! field access reads or writes the field's bytes in the storage that
//! holds the value in place: a variable, a property, a static property, a
//! collection element or an element of a typed array region. A `CString`
//! or `Utf16String` is an object holding one NUL-terminated buffer the
//! shared runtime owns, released with the object. A handle is a token of
//! the host handle table, which gives handle `n` to its `n`th entry.

use super::body::Walk;
use super::host::{c_codec, element_codec};
use super::{malformed, Context, Emit};
use crate::mir::{
    self, ForeignAggregateExpression, ForeignFieldAccess, InlinePlace,
    NullableForeignAggregateExpression, Rvalue, Type,
};
use crate::source::Span;

/// Storage that holds a foreign struct or union in place.
enum Place {
    /// A PHP place a reference can bind: a variable, a property, a static
    /// property or a collection element.
    Variable(String),
    /// Element `index` of the typed array region `region`, which the
    /// region reads and writes whole.
    RegionElement {
        region: String,
        index: String,
        site: String,
    },
}

/// A PHP string literal of `bytes`.
pub(super) fn bytes_literal(bytes: &[u8]) -> String {
    let mut literal = String::with_capacity(bytes.len() * 4 + 2);
    literal.push('"');
    for byte in bytes {
        literal.push_str(&format!("\\x{byte:02x}"));
    }
    literal.push('"');
    literal
}

/// A foreign struct or union constant: its bytes on the target.
pub(super) fn constant(context: &Context<'_>, value: &mir::ForeignAggregateConstant) -> String {
    context.uses_c_layout.set(true);
    bytes_literal(&value.bytes())
}

impl Walk<'_, '_> {
    pub(super) fn foreign_aggregate(&mut self, value: &ForeignAggregateExpression) -> Emit<String> {
        self.context.uses_c_layout.set(true);
        match value {
            ForeignAggregateExpression::Construct { ty, fields, span } => {
                let mut stored = Vec::with_capacity(fields.len());
                for field in fields {
                    stored.push(self.field_store(
                        field.offset,
                        &field.value,
                        field.copied_elements,
                        *span,
                    )?);
                }
                Ok(format!(
                    "__DoriaCLayout::build({}, [{}])",
                    ty.size,
                    stored.join(", ")
                ))
            }
            ForeignAggregateExpression::Local { local, .. }
            | ForeignAggregateExpression::NullableLocalAssumeNonNull { local, .. } => {
                self.operand_local(*local, false)
            }
            ForeignAggregateExpression::Property {
                object, property, ..
            } => self.property(*object, *property),
            ForeignAggregateExpression::Static { id, .. } => self.context.static_property(*id),
            ForeignAggregateExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            ForeignAggregateExpression::CollectionIndex {
                collection,
                index,
                index_span,
                positional,
                remove,
                ..
            } => self.element(*collection, index, *positional, *remove, *index_span),
            ForeignAggregateExpression::RegionIndex {
                region,
                index,
                index_span,
                ..
            } => self.region_index(*region, index, *index_span),
            ForeignAggregateExpression::MixedPayload { mixed, .. } => {
                self.mixed_payload(*mixed, false)
            }
        }
    }

    pub(super) fn nullable_foreign_aggregate(
        &mut self,
        value: &NullableForeignAggregateExpression,
    ) -> Emit<String> {
        self.context.uses_c_layout.set(true);
        match value {
            NullableForeignAggregateExpression::Null(_) => Ok("null".into()),
            NullableForeignAggregateExpression::Present(value) => self.foreign_aggregate(value),
            NullableForeignAggregateExpression::Local { local, .. } => {
                self.operand_local(*local, false)
            }
            NullableForeignAggregateExpression::Property {
                object, property, ..
            } => self.property(*object, *property),
            NullableForeignAggregateExpression::Static { id, .. } => {
                self.context.static_property(*id)
            }
            NullableForeignAggregateExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            NullableForeignAggregateExpression::CollectionIndex {
                collection,
                index,
                index_span,
                positional,
                remove,
                ..
            } => self.element(*collection, index, *positional, *remove, *index_span),
            NullableForeignAggregateExpression::CollectionGet {
                collection,
                key,
                access,
                index_span,
                ..
            } => self.optional_element(*collection, key, *access, *index_span),
        }
    }

    /// One field a construction or a field write stores, as
    /// `__DoriaCLayout::build` reads it: `[offset, codec, value]`, or for a
    /// fixed-length array field copied from a region
    /// `[offset, elementCodec, region, count, start, end, callable]`.
    fn field_store(
        &mut self,
        offset: u64,
        value: &Rvalue,
        copied_elements: Option<u64>,
        span: Span,
    ) -> Emit<String> {
        let ty = value.ty();
        let text = self.rvalue(value)?;
        Ok(match copied_elements {
            None => format!("[{offset}, {}, {text}]", c_codec(self.context, ty)?),
            Some(count) => format!(
                "[{offset}, {}, {text}, {count}, {}]",
                element_codec(self.context, ty)?,
                self.site_arguments(span)
            ),
        })
    }

    /// One field access of the foreign struct or union `aggregate` holds
    /// in place, whose field starts `offset` bytes into it.
    pub(super) fn foreign_field(
        &mut self,
        aggregate: &InlinePlace,
        offset: u64,
        access: &ForeignFieldAccess,
        span: Span,
    ) -> Emit<()> {
        self.context.uses_c_layout.set(true);
        match access {
            ForeignFieldAccess::Read { target } => {
                let Some(definition) = self.function.locals.get(target.0) else {
                    return malformed("a field read names a missing target");
                };
                let codec = c_codec(self.context, definition.ty)?;
                let bytes = match self.inline_place(aggregate)? {
                    Place::Variable(place) => place,
                    Place::RegionElement {
                        region,
                        index,
                        site,
                    } => format!("{region}->get({index}, {site})"),
                };
                let target = self.local(*target)?;
                self.line(&format!(
                    "{target} = __DoriaCLayout::field({bytes}, {offset}, {codec});"
                ));
            }
            ForeignFieldAccess::Write {
                value,
                copied_elements,
            } => {
                let place = self.inline_place(aggregate)?;
                let field = self.field_store(offset, value, *copied_elements, span)?;
                let store = |bytes: &str| -> String {
                    match copied_elements {
                        None => format!("__DoriaCLayout::setField({bytes}, ...{field});"),
                        Some(_) => format!("__DoriaCLayout::setElements({bytes}, ...{field});"),
                    }
                };
                match place {
                    Place::Variable(place) => {
                        let line = store(&place);
                        self.line(&line);
                    }
                    Place::RegionElement {
                        region,
                        index,
                        site,
                    } => {
                        let position = self.temporary("element_index");
                        let element = self.temporary("element");
                        self.line(&format!("${position} = {index};"));
                        self.line(&format!("${element} = {region}->get(${position}, {site});"));
                        let line = store(&format!("${element}"));
                        self.line(&line);
                        self.line(&format!("{region}->set(${position}, ${element}, {site});"));
                    }
                }
            }
            ForeignFieldAccess::Region { target, length } => {
                let Some(definition) = self.function.locals.get(target.0) else {
                    return malformed("a field region names a missing target");
                };
                let ty = definition.ty;
                let writable = matches!(
                    ty,
                    Type::Region(kind) | Type::NullableRegion(kind) if kind.is_writable()
                );
                let codec = element_codec(self.context, ty)?;
                self.context.uses_array_regions.set(true);
                let region = match self.inline_place(aggregate)? {
                    Place::Variable(place) => format!(
                        "__DoriaArrayRegion::ofField({place}, {offset}, {codec}, {length}, {writable})"
                    ),
                    Place::RegionElement {
                        region,
                        index,
                        site,
                    } => format!(
                        "__DoriaArrayRegion::ofElementField({region}, {index}, {offset}, {codec}, {length}, {writable}, {site})"
                    ),
                };
                let target = self.local(*target)?;
                self.line(&format!("{target} = {region};"));
            }
        }
        Ok(())
    }

    /// The storage that holds the value `place` names in place. A present
    /// `?Name` is its bytes, as a `Name` is.
    fn inline_place(&mut self, place: &InlinePlace) -> Emit<Place> {
        Ok(match *place {
            InlinePlace::Local(local) | InlinePlace::NullableLocalAssumeNonNull(local) => {
                self.materialize(local)?;
                Place::Variable(self.local(local)?)
            }
            InlinePlace::Property { object, property }
            | InlinePlace::NullablePropertyAssumeNonNull { object, property } => {
                self.materialize(object)?;
                Place::Variable(self.property(object, property)?)
            }
            InlinePlace::Static(id) | InlinePlace::NullableStaticAssumeNonNull(id) => {
                Place::Variable(self.context.static_property(id)?)
            }
            InlinePlace::CollectionElement {
                collection,
                index,
                positional,
                index_span,
            }
            | InlinePlace::NullableCollectionElementAssumeNonNull {
                collection,
                index,
                positional,
                index_span,
            } => {
                self.materialize(collection)?;
                self.materialize(index)?;
                let index = self.local(index)?;
                Place::Variable(self.element_place_at(collection, index, positional, index_span)?)
            }
            InlinePlace::RegionElement {
                region,
                index,
                index_span,
            } => {
                self.materialize(region)?;
                self.materialize(index)?;
                Place::RegionElement {
                    region: self.local(region)?,
                    index: self.local(index)?,
                    site: self.region_site(index_span),
                }
            }
        })
    }

    /// `CString::from($text)` and `Utf16String::from($text)`, which panic
    /// with P1705 at `span` when the text contains NUL, or their `tryFrom`,
    /// which gives null instead, when `span` is `None`.
    pub(super) fn foreign_string(
        &mut self,
        collection: mir::CollectionTypeId,
        text: &mir::StringExpression,
        span: Option<Span>,
    ) -> Emit<String> {
        let mir::CollectionKind::ForeignString(encoding) =
            self.context.collection_type(collection)?.kind
        else {
            return malformed("a foreign string builds another collection");
        };
        self.context.uses_foreign_strings.set(true);
        let text = self.string(text)?;
        let unit = encoding.unit_bytes();
        Ok(match span {
            Some(span) => format!(
                "__DoriaForeignString::from({text}, {unit}, {})",
                self.site_arguments(span)
            ),
            None => format!("__DoriaForeignString::tryFrom({text}, {unit})"),
        })
    }
}

/// The shared runtime's foreign strings (Decision 0148 section 9). A
/// `CString` or `Utf16String` holds the address of one NUL-terminated
/// buffer of its code units, which the shared runtime allocates and the
/// object releases once, when its last owner lets it go. Unsafe code reads
/// the buffer in place.
pub(in crate::codegen_php) const FOREIGN_STRING_RUNTIME: &str = r#"
final class __DoriaForeignString
{
    private function __construct(private ?FFI\CData $buffer, private readonly int $units,
        private readonly int $unitBytes) {}

    /** `$text` as NUL-terminated code units of `$unitBytes` bytes; P1705 when it holds NUL. */
    public static function from(string $text, int $unitBytes, int $start, int $end, string $callable): self
    {
        if (str_contains($text, "\0")) { __doria_panic("P1705", $start, $end, null, $callable); }
        return self::tryFrom($text, $unitBytes);
    }

    /** As `from`, null when the text holds NUL. */
    public static function tryFrom(string $text, int $unitBytes): ?self
    {
        if (str_contains($text, "\0")) { return null; }
        $runtime = __DoriaNativeIo::get();
        $string = $runtime->dr_v1_string_from_utf8($text, strlen($text));
        try {
            $buffer = $unitBytes === 1
                ? $runtime->dr_v2_c_string_try_from(null, $string)
                : $runtime->dr_v2_utf16_string_try_from(null, $string);
        } finally {
            $runtime->dr_v1_string_release($string);
        }
        if ($buffer === null || FFI::isNull($buffer)) { __DoriaNativeIo::fail("protocol", "no foreign string buffer"); }
        // A UTF-16 code unit per code point, two for one past U+FFFF.
        $units = $unitBytes === 1
            ? strlen($text)
            : preg_match_all('/[^\x80-\xBF]/', $text) + preg_match_all('/[\xF0-\xF7]/', $text);
        return new self($buffer, $units, $unitBytes);
    }

    /**
     * The foreign string whose `$units` code units of `$unitBytes` bytes
     * unsafe code gave back at `$data`, as a buffer the host owns.
     */
    public static function __doriaFromUnits(FFI\CData $data, int $units, int $unitBytes): self
    {
        $runtime = __DoriaNativeIo::get();
        if ($unitBytes === 1) {
            return self::tryFrom($units === 0 ? "" : FFI::string($data, $units), 1);
        }
        $copy = $runtime->new("uint8_t[" . ($units * 2 + 2) . "]");
        if ($units !== 0) { FFI::memcpy($copy, $data, $units * 2); }
        $string = $runtime->dr_v2_string_from_utf16(null, $runtime->cast("uint16_t *", FFI::addr($copy)));
        if ($string === null) { __DoriaNativeIo::fail("protocol", "foreign string content is not UTF-16"); }
        $length = $runtime->dr_v1_string_length($string);
        $text = $length === 0 ? "" : FFI::string($runtime->dr_v1_string_data($string), $length);
        $runtime->dr_v1_string_release($string);
        return self::tryFrom($text, 2);
    }

    /** The buffer's code units, without the NUL. */
    public function __doriaData(): FFI\CData { return $this->buffer; }

    /** The count of code units, without the NUL. */
    public function __doriaUnits(): int { return $this->units; }

    public function __destruct()
    {
        if ($this->buffer !== null) {
            $buffer = $this->buffer;
            $this->buffer = null;
            __DoriaNativeIo::get()->dr_v1_foreign_string_free($buffer);
        }
    }
}

"#;

/// The host handle table (Decision 0148 sections 11 and 23). Handle `n` is
/// the table's `n`th entry; reclaiming a handle empties its entry.
pub(in crate::codegen_php) const HANDLE_RUNTIME: &str = r#"
final class __DoriaHandles
{
    private static array $entries = [];

    /** `Handle::create` and `toHandle`: the handle of `$value`, which C keeps. */
    public static function create(mixed $value): int
    {
        self::$entries[] = [$value];
        return count(self::$entries);
    }

    /** The value handle `$handle` holds: taken out when `$reclaim`, lent otherwise. */
    public static function value(int $handle, bool $reclaim): mixed
    {
        $entry = self::$entries[$handle - 1] ?? null;
        if ($entry === null) { throw new LogicException("handle " . $handle . " holds no value"); }
        if ($reclaim) { self::$entries[$handle - 1] = null; }
        return $entry[0];
    }
}

"#;
