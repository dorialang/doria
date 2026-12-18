//! Compatibility storage for collections whose checked operations call Doria code.

pub(super) const RUNTIME: &str = r#"

final class __DoriaCoreCollection extends __DoriaOrderedCollection implements IteratorAggregate
{
    // Modes and callbacks come from checked collection and conformance identities.
    private array $entries = [];
    private array $buckets = [];
    private int $next = 0;
    private static ?string $seed = null;
    public function __construct(private int $mode, private mixed $hashValue,
        private mixed $equalsValue, private mixed $compareValue,
        private mixed $duplicateKey, private mixed $duplicateValue) {}

    private function isMap(): bool { return $this->mode === 1 || $this->mode === 3; }
    private function element(int $index): mixed { return $this->entries[$index][$this->isMap() ? 0 : 1]; }
    private function mix(int $raw): string
    {
        self::$seed ??= random_bytes(16);
        return hash_hmac('sha256', pack('J', $raw), self::$seed);
    }
    private function locate(mixed $key): array
    {
        if ($this->mode < 2) {
            $raw = ($this->hashValue)($key);
            $hash = $this->mix($raw);
            foreach ($this->buckets[$hash] ?? [] as $index => $_) {
                if (($this->equalsValue)($this->element($index), $key)) { return [$index, $hash]; }
            }
            return [-1, $hash];
        }
        $low = 0;
        $high = count($this->entries);
        while ($low < $high) {
            $middle = $low + intdiv($high - $low, 2);
            if (($this->compareValue)($this->element($middle), $key) < 0) { $low = $middle + 1; }
            else { $high = $middle; }
        }
        return [$low < count($this->entries) && ($this->compareValue)($this->element($low), $key) === 0 ? $low : -1, $low];
    }

    private function insert(array $entry, mixed $position): void
    {
        if ($this->mode < 2) {
            $index = $this->next++;
            $entry[2] = $position;
            $this->entries[$index] = $entry;
            $this->buckets[$position][$index] = true;
        } else { array_splice($this->entries, $position, 0, [$entry]); }
    }

    public function get(mixed $key): mixed
    {
        [$index] = $this->locate($key);
        return $index < 0 ? null : $this->entries[$index][1];
    }
    public function required(mixed $key, int $start, int $end, string $callable): mixed
    {
        [$index] = $this->locate($key);
        if ($index < 0) { __doria_panic('P1312', $start, $end, null, $callable); }
        return $this->entries[$index][1];
    }
    public function containsKey(mixed $key): bool { return $this->locate($key)[0] >= 0; }
    public function contains(mixed $key): bool
    {
        if ($this->mode !== 4) { return $this->containsKey($key); }
        foreach ($this->entries as $entry) { if (($this->equalsValue)($entry[1], $key)) { return true; } }
        return false;
    }
    public function remove(mixed $key): mixed
    {
        [$index] = $this->locate($key);
        if ($index < 0) { return $this->isMap() ? null : false; }
        $entry = $this->entries[$index];
        if ($this->mode < 2) {
            unset($this->entries[$index], $this->buckets[$entry[2]][$index]);
            if (!$this->buckets[$entry[2]]) { unset($this->buckets[$entry[2]]); }
        } else { array_splice($this->entries, $index, 1); }
        if ($this->isMap()) { __doria_drop_value($entry[0]); return $entry[1]; }
        __doria_drop_value($entry[1]);
        return true;
    }
    public function clear(): void
    {
        $entries = $this->entries;
        $this->entries = $this->buckets = $this->hashes = [];
        self::releasePairsInReverse($entries);
    }

    // Select the complete path before moving any owning slot. A checked compare
    // failure leaves every existing entry available for ordinary cleanup.
    private static function destination(int $root, int $replacement, int $count, bool $maximum, callable $compare): int
    {
        while (($left = $root * 2 + 1) < $count) {
            $right = $left + 1;
            $direction = $maximum ? 1 : -1;
            $child = $right < $count && $compare($right, $left) === $direction ? $right : $left;
            if ($compare($replacement, $child) !== -$direction) { break; }
            $root = $child;
        }
        return $root;
    }
    private static function rotate(int $root, int $destination, callable $swap): void
    {
        for ($cursor = $destination; $cursor !== $root; $cursor = intdiv($cursor - 1, 2)) { $swap($root, $cursor); }
    }
    private static function heapify(int $count, bool $maximum, callable $compare, callable $swap): void
    {
        for ($root = intdiv($count, 2) - 1; $root >= 0; --$root) {
            self::rotate($root, self::destination($root, $root, $count, $maximum, $compare), $swap);
        }
    }
    private function comparePositions(int $left, int $right): int { return ($this->compareValue)($this->element($left), $this->element($right)); }
    private static function sort(int $count, callable $compare, callable $swap): void
    {
        self::heapify($count, true, $compare, $swap);
        for ($end = $count - 1; $end > 0; --$end) {
            $swap(0, $end);
            self::rotate(0, self::destination(0, 0, $end, true, $compare), $swap);
        }
    }
    private function swap(int $left, int $right): void { [$this->entries[$left], $this->entries[$right]] = [$this->entries[$right], $this->entries[$left]]; }
    public function pop(): mixed
    {
        $last = count($this->entries) - 1;
        if ($last < 0) { return null; }
        $destination = self::destination(0, $last, $last, false, fn($left, $right) => $this->comparePositions($left, $right));
        $this->swap(0, $last);
        $result = array_pop($this->entries);
        self::rotate(0, $destination, fn($left, $right) => $this->swap($left, $right));
        return $result[1];
    }

    private function duplicateEntry(array $entry): array
    {
        $key = null;
        try {
            $key = $this->duplicateKey === null ? $entry[0] : ($this->duplicateKey)($entry[0]);
            $value = $this->duplicateValue === null ? $entry[1] : ($this->duplicateValue)($entry[1]);
            return [$key, $value];
        } catch (__DoriaCheckedError $error) { __doria_drop_value($key); __doria_rethrow_checked_error($error); }
    }

    private function appendDuplicate(array $entry): void
    {
        $entry = $this->duplicateEntry($entry);
        try {
            if ($this->mode === 0) {
                $hash = $this->mix(($this->hashValue)($entry[1]));
                $this->insert($entry, $hash);
            } else { $this->entries[] = $entry; }
        } catch (__DoriaCheckedError $error) {
            __doria_drop_value($entry[1]);
            __doria_drop_value($entry[0]);
            __doria_rethrow_checked_error($error);
        }
    }
    private function algebra(self $other, string $operation): self
    {
        $result = new self($this->mode, $this->hashValue, $this->equalsValue, $this->compareValue, $this->duplicateKey, $this->duplicateValue);
        try {
            foreach ($this->entries as $entry) {
                if ($operation === 'union' || ($operation === 'intersect') === $other->contains($entry[1])) {
                    $result->appendDuplicate($entry);
                }
            }
            if ($operation === 'union') {
                foreach ($other->entries as $entry) {
                    if (!$this->contains($entry[1])) { $result->appendDuplicate($entry); }
                }
            }
            if ($this->mode === 2) {
                self::sort(count($result->entries), fn($left, $right) => $result->comparePositions($left, $right), fn($left, $right) => $result->swap($left, $right));
            }
            return $result;
        } catch (__DoriaCheckedError $error) { $result->clear(); __doria_rethrow_checked_error($error); }
    }
    public function union(self $other): self { return $this->algebra($other, 'union'); }
    public function intersect(self $other): self { return $this->algebra($other, 'intersect'); }
    public function difference(self $other): self { return $this->algebra($other, 'difference'); }
    public function __get(string $name): mixed
    {
        if ($name === 'count') { return count($this->entries); }
        if ($name === 'isEmpty') { return !$this->entries; }
        if ($name === 'first' || $name === 'peek') { return $this->entries ? $this->entries[array_key_first($this->entries)][1] : null; }
        if ($name === 'last') { return $this->entries ? $this->entries[array_key_last($this->entries)][1] : null; }
        if ($name === 'keys' || $name === 'values') { return $this->projection($name === 'keys' ? 0 : 1); }
        return null;
    }
    private function projection(int $component): Traversable
    {
        foreach ($this->entries as $entry) { yield $entry[$component]; }
    }
    public function &getIterator(): Traversable
    {
        foreach ($this->entries as $index => $entry) { yield ($this->isMap() ? $entry[0] : $index) => $this->entries[$index][1]; }
    }

    // A positional store for PHP output from MIR: MIR computes every hash,
    // comparison and position, and the store keeps entries in that order
    // with each entry's hash beside it.
    private array $hashes = [];
    public static function positional(int $mode): self { return new self($mode, null, null, null, null, null); }
    public function count(): int { return count($this->entries); }
    public function pairs(): array
    {
        $pairs = [];
        foreach ($this->entries as $position => $entry) { $pairs[] = [$this->isMap() ? $entry[0] : $position, $entry[1]]; }
        return $pairs;
    }
    public function &place(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        $this->requirePosition($position, $start, $end, $callable);
        return $this->entries[$position][1];
    }
    public function keyAt(int $position): mixed { return $this->entries[$position][0]; }
    public function insertAt(int $position, mixed $key, mixed $value, ?int $hash): void
    {
        array_splice($this->entries, $position, 0, [[$key, $value]]);
        if ($hash !== null) { array_splice($this->hashes, $position, 0, [$hash]); }
    }
    public function removeAt(int $position): array
    {
        if ($this->hashes) { array_splice($this->hashes, $position, 1); }
        return array_splice($this->entries, $position, 1)[0];
    }
    public function swapAt(int $left, int $right): void
    {
        [$this->entries[$left], $this->entries[$right]] = [$this->entries[$right], $this->entries[$left]];
        if ($this->hashes) { [$this->hashes[$left], $this->hashes[$right]] = [$this->hashes[$right], $this->hashes[$left]]; }
    }
    public function exchange(int $position, mixed $value): mixed
    {
        $previous = $this->entries[$position][1];
        $this->entries[$position][1] = $value;
        return $previous;
    }
    // The next position after `$previous` (-1 to start) whose hash is
    // `$hash`, or -1.
    public function hashNext(int $hash, int $previous): int
    {
        for ($position = $previous + 1, $count = count($this->hashes); $position < $count; ++$position) {
            if ($this->hashes[$position] === $hash) { return $position; }
        }
        return -1;
    }
    public function hashPosition(int $slot): int
    {
        if ($slot < 0 || $slot >= count($this->entries)) {
            throw new LogicException("compiler invariant violated: core collection hash candidate is absent");
        }
        return $slot;
    }
}
"#;
