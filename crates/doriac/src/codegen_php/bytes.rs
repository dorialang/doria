//! Fixed-length owned byte storage for the PHP compatibility backend.

pub(super) fn emit_runtime(output: &mut String, native: bool) {
    let storage = if native {
        "__DoriaNativeIo::get()->new(\"uint8_t[\" . $length . \"]\")"
    } else {
        "array_fill(0, $length, 0)"
    };
    output.push_str(&RUNTIME.replace("__DORIA_BYTE_STORAGE__", storage));
}

const RUNTIME: &str = r#"
final class __DoriaBytes implements Countable, IteratorAggregate, __DoriaValueEquatable
{
    private ?FFI\CData $nativeBase = null;
    private readonly WeakReference $regionStorage;
    /** Whether these are text's bytes, which only the regions over them own. */
    private bool $text = false;

    private function __construct(private array|FFI\CData $values, private readonly int $length,
        private ?FFI\CData $nativeOwner = null)
    {
        $this->regionStorage = WeakReference::create($this);
    }

    public static function __doriaFromNativeBytes(FFI\CData $owner): self
    {
        $runtime = __DoriaNativeIo::get();
        $length = $runtime->dr_v1_bytes_length($owner);
        return new self($length === 0 ? [] : $runtime->cast('uint8_t *', $runtime->dr_v1_bytes_data($owner)), $length, $owner);
    }

    /**
     * `$length` bytes of memory a foreign library owns at `$data`, read and
     * written in place. Nothing frees them: their owner does.
     */
    public static function __doriaFromForeign(FFI\CData $data, int $length): self
    {
        return new self($length === 0 ? [] : $data, $length);
    }

    public function __destruct()
    {
        if ($this->nativeOwner !== null) {
            $owner = $this->nativeOwner;
            $this->nativeOwner = null;
            __DoriaNativeIo::get()->dr_v1_bytes_free($owner);
        }
    }

    public static function allocate(int $length, int $start, int $end, string $callable): self
    {
        if ($length < 0) {
            __doria_panic("P1303", $start, $end, null, $callable, ["length" => [1, $length]]);
        }
        try {
            return new self($length === 0 ? [] : __DORIA_BYTE_STORAGE__, $length);
        } catch (ValueError|FFI\Exception) {
            __doria_panic("P1302", $start, $end, null, $callable);
        }
    }

    public static function fromArray(array $values, int $start, int $end, string $callable): self
    {
        $copy = self::allocate(count($values), $start, $end, $callable);
        $index = 0;
        foreach ($values as $value) {
            $copy->values[$index++] = $value;
        }
        return $copy;
    }

    /** The UTF-8 bytes of `$text`, which a readonly region views. */
    public static function __doriaFromText(string $text, int $start, int $end, string $callable): self
    {
        $bytes = self::allocate(strlen($text), $start, $end, $callable);
        foreach (unpack('C*', $text) ?: [] as $index => $value) {
            $bytes->values[$index - 1] = $value;
        }
        $bytes->text = true;
        return $bytes;
    }

    public function __doriaIsText(): bool { return $this->text; }

    /** The place of the first line feed from $start on, or $end. */
    public function __doriaLineEnd(int $start, int $end): int
    {
        while ($start < $end && $this->values[$start] !== 10) { $start++; }
        return $start;
    }

    /** The bytes from $start as a string when they are valid UTF-8, else null. */
    public function __doriaUtf8String(int $start = 0, ?int $length = null): ?string
    {
        $text = '';
        $end = $length === null ? $this->length : $start + $length;
        for ($index = $start; $index < $end; $index++) {
            $text .= chr($this->values[$index]);
        }
        // PCRE rejects overlong forms, surrogates and code points past U+10FFFF,
        // matching the native validator.
        return preg_match('//u', $text) === 1 ? $text : null;
    }

    public function toArray(): array
    {
        $copy = [];
        $length = $this->length;
        for ($index = 0; $index < $length; ++$index) {
            $copy[] = $this->values[$index];
        }
        return $copy;
    }

    public function count(): int
    {
        return $this->length;
    }

    public function getRegion(int $offset, int $length, int $start, int $end, string $callable): __DoriaByteRegion
    {
        return __DoriaByteRegion::fromBytes($this, $offset, $length, false, $start, $end, $callable);
    }

    public function getWritableRegion(int $offset, int $length, int $start, int $end, string $callable): __DoriaByteRegion
    {
        return __DoriaByteRegion::fromBytes($this, $offset, $length, true, $start, $end, $callable);
    }

    public function getIterator(): Traversable
    {
        // Index the owner instead of retaining a snapshot of its storage.
        $length = $this->length;
        for ($index = 0; $index < $length; ++$index) {
            yield $index => $this->values[$index];
        }
    }

    private function checkIndex(int $index, int $start, int $end, string $callable): void
    {
        $length = $this->length;
        if ($index < 0 || $index >= $length) {
            __doria_panic("P1301", $start, $end, null, $callable,
                ["index" => [1, $index], "length" => [2, $length]]);
        }
    }

    public function get(int $index, int $start, int $end, string $callable): int
    {
        $this->checkIndex($index, $start, $end, $callable);
        return $this->values[$index];
    }

    public function set(int $index, int $value, int $start, int $end, string $callable): void
    {
        $this->checkIndex($index, $start, $end, $callable);
        $this->values[$index] = $value;
    }

    /**
     * The one address view of this storage. A native call names a range by this
     * base, this owner's count, and integers; the runtime checks the range and
     * forms the address, so no call allocates an interior view. PHP-array and
     * empty storage have no base, and the runtime rejects a nonempty range there.
     */
    public function __doriaNativeBase(): ?FFI\CData
    {
        if ($this->length === 0 || !($this->values instanceof FFI\CData)) { return null; }
        return $this->nativeBase ??= FFI::addr($this->values[0]);
    }

    /** WritableByteRegion::copyFrom storage step; the caller checked both ranges. */
    public function __doriaCopyFrom(int $offset, self $source, int $sourceOffset, int $count): void
    {
        if ($count === 0) { return; }
        if ($this->values instanceof FFI\CData && $source->values instanceof FFI\CData) {
            // The runtime copies correctly when copyWithin's ranges overlap.
            __DoriaNativeIo::get()->dr_v1_host_byte_range_copy(
                $this->__doriaNativeBase(), $this->length, $offset,
                $source->__doriaNativeBase(), $source->length, $sourceOffset, $count);
            return;
        }
        $bytes = [];
        for ($index = 0; $index < $count; ++$index) {
            $bytes[] = $source->values[$sourceOffset + $index];
        }
        foreach ($bytes as $index => $value) {
            $this->values[$offset + $index] = $value;
        }
    }

    public function __doriaEquals(mixed $other): bool
    {
        if (!($other instanceof self)) { return false; }
        $length = $this->length;
        if ($length !== $other->length) { return false; }
        for ($index = 0; $index < $length; ++$index) {
            if ($this->values[$index] !== $other->values[$index]) { return false; }
        }
        return true;
    }
}

final class __DoriaByteRegion implements Countable
{
    /**
     * The bytes a region holds itself because no other owner keeps them:
     * a text's bytes, which never change, or a view of foreign memory.
     */
    private ?__DoriaBytes $held = null;

    private function __construct(private readonly WeakReference $storage,
        private readonly int $offset, private readonly int $length,
        private readonly bool $writable) {}

    public function __doriaRegionOffset(): int { return $this->offset; }

    /*
     * A region held in its fields: its storage, start and length, with
     * null for each when an absent region is held. These helpers check and
     * address a region in its fields and build no object; __doriaFromFields
     * builds one where a value held in fields meets code that holds the
     * object, and __doriaIntoFields reads an object's fields.
     */

    public static function __doriaFromFields(?__DoriaBytes $bytes, ?int $start, ?int $length,
        bool $writable): ?self
    {
        if ($bytes === null) { return null; }
        $region = new self(WeakReference::create($bytes), $start, $length, $writable);
        if ($bytes->__doriaIsText()) { $region->text = $bytes; }
        return $region;
    }

    public static function __doriaIntoFields(?self $region, mixed &$start = null,
        mixed &$length = null): ?__DoriaBytes
    {
        if ($region === null) {
            $start = null;
            $length = null;
            return null;
        }
        $start = $region->offset;
        $length = $region->length;
        return $region->source();
    }

    /** The storage of `$source->getRegion($offset, $length)` over Bytes. */
    public static function __doriaOfBytes(__DoriaBytes $source, int $offset, int $length,
        int $start, int $end, string $callable): __DoriaBytes
    {
        self::checkRegion(count($source), $offset, $length, $start, $end, $callable);
        return $source;
    }

    /** The storage of a region of text's UTF-8 bytes. */
    public static function __doriaOfText(string $text, int $offset, int $length,
        int $start, int $end, string $callable): __DoriaBytes
    {
        self::checkRegion(strlen($text), $offset, $length, $start, $end, $callable);
        return __DoriaBytes::__doriaFromText($text, $start, $end, $callable);
    }

    /** The storage of a region of a region held in its fields. */
    public static function __doriaWithin(__DoriaBytes $bytes, int $regionLength, int $offset,
        int $length, int $start, int $end, string $callable): __DoriaBytes
    {
        self::checkRegion($regionLength, $offset, $length, $start, $end, $callable);
        return $bytes;
    }

    private static function checkFieldIndex(int $regionLength, int $index, int $start, int $end,
        string $callable): void
    {
        if ($index < 0 || $index >= $regionLength) {
            __doria_panic("P1301", $start, $end, null, $callable,
                ["index" => [1, $index], "length" => [2, $regionLength]]);
        }
    }

    public static function __doriaGet(__DoriaBytes $bytes, int $regionStart, int $regionLength,
        int $index, int $start, int $end, string $callable): int
    {
        self::checkFieldIndex($regionLength, $index, $start, $end, $callable);
        return $bytes->get($regionStart + $index, $start, $end, $callable);
    }

    public static function __doriaSet(__DoriaBytes $bytes, int $regionStart, int $regionLength,
        int $index, int $value, int $start, int $end, string $callable): void
    {
        self::checkFieldIndex($regionLength, $index, $start, $end, $callable);
        $bytes->set($regionStart + $index, $value, $start, $end, $callable);
    }

    public static function __doriaCopyWithin(__DoriaBytes $bytes, int $regionStart,
        int $regionLength, int $offset, int $length, int $destination, int $start, int $end,
        string $callable): void
    {
        // Same order as the native runtime: source range first, then destination.
        self::checkRegion($regionLength, $offset, $length, $start, $end, $callable);
        self::checkRegion($regionLength, $destination, $length, $start, $end, $callable);
        $bytes->__doriaCopyFrom($regionStart + $destination, $bytes, $regionStart + $offset, $length);
    }

    /** WritableByteRegion::copyFrom with both regions in their fields. */
    public static function __doriaCopyBetween(__DoriaBytes $bytes, int $regionStart,
        int $regionLength, __DoriaBytes $sourceBytes, int $sourceStart, int $sourceLength): int
    {
        $count = min($regionLength, $sourceLength);
        $bytes->__doriaCopyFrom($regionStart, $sourceBytes, $sourceStart, $count);
        return $count;
    }

    /** The live owner of a scalar region; the caller holds it through the native call. */

    private static function checkRegion(int $sourceLength, int $offset, int $length,
        int $start, int $end, string $callable): void
    {
        if ($offset < 0 || $length < 0 || $offset > $sourceLength || $length > $sourceLength - $offset) {
            __doria_panic("P1304", $start, $end, null, $callable,
                ["offset" => [1, $offset], "requestedLength" => [1, $length], "length" => [2, $sourceLength]]);
        }
    }

    public static function fromBytes(__DoriaBytes $source, int $offset, int $length,
        bool $writable, int $start, int $end, string $callable): self
    {
        self::checkRegion(count($source), $offset, $length, $start, $end, $callable);
        return new self(WeakReference::create($source), $offset, $length, $writable);
    }

    /** `$text->byteRegion` and its ranges: a readonly view of the text's UTF-8 bytes. */
    public static function fromText(string $text, int $offset, int $length,
        int $start, int $end, string $callable): self
    {
        self::checkRegion(strlen($text), $offset, $length, $start, $end, $callable);
        $bytes = __DoriaBytes::__doriaFromText($text, $start, $end, $callable);
        $region = new self(WeakReference::create($bytes), $offset, $length, false);
        $region->held = $bytes;
        return $region;
    }

    /**
     * A region over `$bytes`, which view memory a foreign library owns:
     * unsafe code returned it, and the region holds the view itself.
     */
    public static function __doriaForeign(__DoriaBytes $bytes, bool $writable): self
    {
        $region = new self(WeakReference::create($bytes), 0, count($bytes), $writable);
        $region->held = $bytes;
        return $region;
    }

    /**
     * The region of `$length` bytes from `$offset` in this one's storage
     * that unsafe code returned, with the access the code gave it.
     */
    public function __doriaView(int $offset, int $length, bool $writable): self
    {
        $region = new self($this->storage, $this->offset + $offset, $length, $writable);
        $region->held = $this->held;
        return $region;
    }

    private function source(): __DoriaBytes
    {
        return $this->storage->get() ?? throw new LogicException("MIR byte region outlived its source");
    }

    public function count(): int { return $this->length; }

    /** The live owner a native transfer addresses; the caller holds it through the call. */
    public function __doriaNativeStorage(bool $writable): __DoriaBytes
    {
        if ($writable && !$this->writable) {
            throw new LogicException("MIR native transfer upgraded readonly access");
        }
        return $this->source();
    }

    public function getRegion(int $offset, int $length, int $start, int $end, string $callable): self
    {
        self::checkRegion($this->length, $offset, $length, $start, $end, $callable);
        $region = new self($this->storage, $this->offset + $offset, $length, false);
        $region->held = $this->held;
        return $region;
    }

    public function copyWithin(int $offset, int $length, int $destination, int $start, int $end, string $callable): void
    {
        if (!$this->writable) { throw new LogicException("MIR region copy wrote through readonly access"); }
        // Same order as the native runtime: source range first, then destination.
        self::checkRegion($this->length, $offset, $length, $start, $end, $callable);
        self::checkRegion($this->length, $destination, $length, $start, $end, $callable);
        $storage = $this->source();
        $storage->__doriaCopyFrom($this->offset + $destination, $storage, $this->offset + $offset, $length);
    }

    public function copyFrom(self $source, int $start, int $end, string $callable): int
    {
        if (!$this->writable) { throw new LogicException("MIR region copy wrote through readonly access"); }
        $count = min($this->length, $source->length);
        $this->source()->__doriaCopyFrom($this->offset, $source->source(), $source->offset, $count);
        return $count;
    }

    public function getWritableRegion(int $offset, int $length, int $start, int $end, string $callable): self
    {
        if (!$this->writable) { throw new LogicException("MIR region upgraded readonly access"); }
        self::checkRegion($this->length, $offset, $length, $start, $end, $callable);
        $region = new self($this->storage, $this->offset + $offset, $length, true);
        $region->held = $this->held;
        return $region;
    }

    private function checkIndex(int $index, int $start, int $end, string $callable): void
    {
        if ($index < 0 || $index >= $this->length) {
            __doria_panic("P1301", $start, $end, null, $callable,
                ["index" => [1, $index], "length" => [2, $this->length]]);
        }
    }

    public function get(int $index, int $start, int $end, string $callable): int
    {
        $this->checkIndex($index, $start, $end, $callable);
        return $this->source()->get($this->offset + $index, $start, $end, $callable);
    }

    public function set(int $index, int $value, int $start, int $end, string $callable): void
    {
        if (!$this->writable) { throw new LogicException("MIR region wrote through readonly access"); }
        $this->checkIndex($index, $start, $end, $callable);
        $this->source()->set($this->offset + $index, $value, $start, $end, $callable);
    }
}

"#;
