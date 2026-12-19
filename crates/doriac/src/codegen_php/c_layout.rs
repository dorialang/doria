//! Values in the target's C layout for PHP output (Decision 0148 sections
//! 6 and 23; amendment of 2026-12-18).
//!
//! A foreign struct or union lives in PHP as a string of its bytes in the
//! target's C layout, so copying the value copies the bytes. A field
//! access reads or writes the field's bytes at its offset, and a union
//! member reads the bytes written last through any member. The same codec
//! converts every FFI-safe value to and from its C bytes: a field, an
//! element of a region over C-layout storage, and a slot of the native
//! companion library.

/// The shared runtime's `__DoriaCLayout`, which PHP output carries when the
/// program holds a foreign struct or union or runs unsafe code.
pub(super) const RUNTIME: &str = r#"
final class __DoriaCLayout
{
    /**
     * A value in its C layout. `$codec` is `[format, size, slotSize,
     * nullForm, payloadOffset, form, class]`: `form` is 0 for a number, 1
     * for a `bool`, 2 for an enum case (`class` lists the cases by index),
     * 3 for an inline value (`class` names its class) and 4 for a foreign
     * struct or union, a string of its bytes; `nullForm` is 0 for a value
     * with no presence, 1 for a presence word then the value at
     * `payloadOffset`, 2 for a value whose all-zero form is null, and 3 for
     * a presence byte then the value at `payloadOffset`.
     */
    public static function encode(array $codec, mixed $value): string
    {
        [$format, $size, $slotSize, $nullForm, $payload, $form, $class] = $codec;
        if ($value === null) { return str_repeat("\0", $slotSize); }
        $bytes = match ($form) {
            1 => pack("C", $value ? 1 : 0),
            2 => pack("l", array_search($value, $class, true)),
            3 => $size === 16
                ? pack("qq", $value->__doriaLowWord(), $value->__doriaHighWord())
                : pack("q", $value->__doriaLowWord()),
            4 => $value,
            default => pack($format, $value),
        };
        if ($nullForm === 1) { $bytes = pack("Q", 1) . str_repeat("\0", $payload - 8) . $bytes; }
        if ($nullForm === 3) { $bytes = "\1" . str_repeat("\0", $payload - 1) . $bytes; }
        return str_pad($bytes, $slotSize, "\0");
    }

    /** The value whose C-layout bytes `$bytes` holds (see `encode`). */
    public static function decode(array $codec, string $bytes): mixed
    {
        [$format, $size, $slotSize, $nullForm, $payload, $form, $class] = $codec;
        if ($nullForm === 1) {
            if (trim(substr($bytes, 0, 8), "\0") === "") { return null; }
            $bytes = substr($bytes, $payload);
        } elseif ($nullForm === 2 && trim(substr($bytes, 0, 8), "\0") === "") {
            return null;
        } elseif ($nullForm === 3) {
            if ($bytes[0] === "\0") { return null; }
            $bytes = substr($bytes, $payload);
        }
        $bytes = substr($bytes, 0, $size);
        return match ($form) {
            1 => unpack("C", $bytes)[1] !== 0,
            2 => $class[unpack("l", $bytes)[1]],
            3 => $size === 16
                ? $class::__doriaFromBits(unpack("q", $bytes)[1], unpack("q", $bytes, 8)[1])
                : $class::__doriaFromBits(unpack("q", $bytes)[1]),
            4 => $bytes,
            default => unpack($format, $bytes)[1],
        };
    }

    /** `$values`, each in its C layout, one after another. */
    public static function pack(array $codec, array $values): string
    {
        $bytes = "";
        foreach ($values as $value) { $bytes .= self::encode($codec, $value); }
        return $bytes;
    }

    /** The `$count` values whose C layouts `$bytes` holds one after another. */
    public static function unpack(array $codec, string $bytes, int $count): array
    {
        $values = [];
        for ($index = 0; $index < $count; $index++) {
            $values[] = self::decode($codec, substr($bytes, $index * $codec[2], $codec[2]));
        }
        return $values;
    }

    /**
     * `new Name(...)`: `$size` zero bytes, then each field `[offset, codec,
     * value]` stored at its offset in order, or a fixed-length array field
     * `[offset, codec, region, count, start, end, callable]` copied from a
     * region of exactly `count` elements (P1704 otherwise).
     */
    public static function build(int $size, array $fields): string
    {
        $bytes = str_repeat("\0", $size);
        foreach ($fields as $field) {
            if (count($field) === 3) {
                self::setField($bytes, $field[0], $field[1], $field[2]);
            } else {
                self::setElements($bytes, ...$field);
            }
        }
        return $bytes;
    }

    /** The field whose C layout starts `$offset` bytes into `$bytes`. */
    public static function field(string $bytes, int $offset, array $codec): mixed
    {
        return self::decode($codec, substr($bytes, $offset, $codec[2]));
    }

    /** Stores `$value` as the field whose C layout starts `$offset` bytes into `$bytes`. */
    public static function setField(string &$bytes, int $offset, array $codec, mixed $value): void
    {
        $bytes = substr_replace($bytes, self::encode($codec, $value), $offset, $codec[2]);
    }

    /**
     * Copies the elements of the readonly region `$source` into the
     * fixed-length array field of `$count` elements at `$offset`. A region of
     * another length panics with P1704 at the construction or assignment.
     */
    public static function setElements(string &$bytes, int $offset, array $codec, object $source,
        int $count, int $start, int $end, string $callable): void
    {
        if (count($source) !== $count) {
            __doria_panic("P1704", $start, $end, null, $callable);
        }
        $elements = self::pack($codec, $source->__doriaElements());
        $bytes = substr_replace($bytes, $elements, $offset, strlen($elements));
    }
}

"#;
