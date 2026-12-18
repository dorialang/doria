//! PHP output (Decision 0148, amendment of 2026-12-18, "PHP Output From
//! Validated MIR"). `from_mir` writes the program's declarations and its
//! entry from validated MIR. This module writes the PHP runtime that text
//! calls and assembles the file.

use std::cell::RefCell;

use crate::ast::MemberAccess;
use crate::backend::{BackendError, BackendOutput};
use crate::mir;
#[cfg(test)]
use crate::php_execution;
use crate::source::Span;

mod bytes;
mod companion;
mod core_collection;
mod diagnostic_sites;
mod float_text;
mod from_mir;
mod integers;
mod interface;
mod native_runtime;
mod numeric_place;
mod shared;
mod standard_io;
mod streams;
mod term;
mod value_result;

const PHP_ERROR_CONTRACT: &str = r#"
interface __DoriaErrorValue
{
    public static function __doriaErrorType(): __DoriaErrorDescriptor;
    public function __doriaErrorDescriptor(): __DoriaErrorDescriptor;
    public function __doriaEnsureErrorOrigin(int $origin, string $callable): void;
    public function __doriaErrorOrigin(): int;
    public function __doriaErrorCallable(): string;
}
"#;

const PHP_CHECKED_ERROR_HELPERS: &str = r#"
final class __DoriaErrorDescriptor
{
    public function __construct(
        public string $typeName,
        public bool $hasTransferredByteCount = false,
    ) {}
}

final class __DoriaCheckedError extends Exception
{
    private bool $__doriaLive = true;

    public function __construct(
        private ?__DoriaErrorValue $error,
        public __DoriaErrorDescriptor $descriptor,
        public int $origin,
    ) {
        parent::__construct("");
    }

    public function error(): __DoriaErrorValue
    {
        if (!$this->__doriaLive || $this->error === null) {
            throw new LogicException("compiler invariant violated: moved Doria error was used");
        }
        return $this->error;
    }

    public function takeError(): __DoriaErrorValue
    {
        $error = $this->error();
        $this->error = null;
        $this->__doriaLive = false;
        return $error;
    }

    public function ensureOrigin(int $origin, string $callable): void
    {
        $error = $this->error();
        $error->__doriaEnsureErrorOrigin($origin, $callable);
        $this->origin = $error->__doriaErrorOrigin();
    }

    public function dropError(): void
    {
        if (!$this->__doriaLive || $this->error === null) {
            return;
        }
        $error = $this->error;
        $this->error = null;
        $this->__doriaLive = false;
        if (function_exists("__doria_drop_value")) {
            __doria_drop_value($error);
        }
    }

    public function __destruct()
    {
        if (__doria_cleanup_enabled()) { $this->dropError(); }
    }
}

// PHP catch bindings are function-scoped; forwarding transfers their carrier.
function __doria_rethrow_checked_error(?__DoriaCheckedError &$caught): never
{
    $forwarded = $caught ?? throw new LogicException('missing Doria checked-error carrier');
    $caught = null;
    throw $forwarded;
}

// A handler takes the Error its carrier holds; the carrier ends there.
function __doria_take_error(?__DoriaCheckedError &$caught): __DoriaErrorValue
{
    $error = ($caught ?? throw new LogicException('missing Doria checked-error carrier'))->takeError();
    $caught = null;
    return $error;
}

function __doria_detach_checked_error(__DoriaCheckedError $caught): __DoriaCheckedError
{
    $previous = $caught->getPrevious();
    while ($previous instanceof __DoriaCheckedError) {
        $previous->dropError();
        $previous = $previous->getPrevious();
    }
    return new __DoriaCheckedError(
        $caught->takeError(),
        $caught->descriptor,
        $caught->origin,
    );
}

function __doria_error_descriptor(string $typeName, bool $hasTransferredByteCount = false): __DoriaErrorDescriptor
{
    static $descriptors = [];
    return $descriptors[$typeName] ??= new __DoriaErrorDescriptor($typeName, $hasTransferredByteCount);
}

function __doria_throw(__DoriaErrorValue $error, int $origin, string $callable): void
{
    $error->__doriaEnsureErrorOrigin($origin, $callable);
    __doria_propagate($error);
}

// Carries an Error that already has its origin on to its handler.
function __doria_propagate(__DoriaErrorValue $error): never
{
    throw new __DoriaCheckedError(
        $error,
        $error->__doriaErrorDescriptor(),
        $error->__doriaErrorOrigin(),
    );
}

function __doria_safe_error_message(string $message): string
{
    $safe = "";
    $length = strlen($message);
    for ($index = 0; $index < $length; ++$index) {
        $byte = ord($message[$index]);
        $safe .= match ($byte) {
            0 => "\\u0000",
            10 => "\n  ",
            13 => "\\r",
            9 => "\\t",
            default => $byte < 0x20 || $byte === 0x7f
                ? sprintf("\\u00%02x", $byte)
                : $message[$index],
        };
    }
    return $safe;
}

function __doria_bound_assertion_text(string $presentation): string
{
    if (strlen($presentation) <= 4096) {
        return $presentation;
    }
    $marker = "...<truncated>";
    $prefix = substr($presentation, 0, 4096 - strlen($marker));
    while ($prefix !== "" && preg_match('//u', $prefix) !== 1) {
        $prefix = substr($prefix, 0, -1);
    }
    return $prefix . $marker;
}

function __doria_assertion_error_message(string $message): string
{
    $escaped = "";
    $length = strlen($message);
    for ($index = 0; $index < $length; ++$index) {
        $byte = ord($message[$index]);
        $escaped .= match ($byte) {
            34 => "\\\"",
            92 => "\\\\",
            10 => "\\n",
            13 => "\\r",
            9 => "\\t",
            default => $byte < 0x20 || $byte === 0x7f
                ? sprintf("\\u00%02x", $byte)
                : $message[$index],
        };
    }
    return __doria_bound_assertion_text($escaped);
}

function __doria_assertion_presentation(mixed $value, string $type): string
{
    if ($value === null) {
        $presentation = "null";
    } elseif ($type === "string" || $type === "?string") {
        $encoded = json_encode($value, JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_SLASHES);
        $presentation = $encoded === false ? "\"<invalid string>\"" : $encoded;
    } elseif ($type === "uint64" || $type === "?uint64") {
        $presentation = sprintf('%u', $value);
    } elseif ($type === "Bytes" || str_ends_with($type, "[]") ||
        preg_match('/^(List|Dictionary|SortedDictionary|Set|SortedSet|PriorityQueue|Deque)</', $type) === 1
    ) {
        return __doria_assertion_collection_presentation($value, $type);
    } elseif (is_bool($value)) {
        $presentation = $value ? "true" : "false";
    } elseif (is_float($value)) {
        $presentation = __doria_float_text($value, ltrim($type, "?") === "float32" ? 32 : 64);
    } elseif (is_int($value)) {
        $presentation = __doria_display($value);
    } elseif ($value instanceof \UnitEnum) {
        $presentation = $type . "::" . $value->name;
    } elseif (str_starts_with($type, "class ")) {
        $presentation = "<" . substr($type, 6) . ">";
    } else {
        $presentation = "<" . $type . ">";
    }
    return __doria_bound_assertion_text($presentation);
}

function __doria_assertion_type_arguments(string $type): array
{
    $open = strpos($type, '<');
    if ($open === false || !str_ends_with($type, '>')) { return []; }
    $arguments = [];
    $start = $open + 1;
    $depth = 0;
    $length = strlen($type) - 1;
    for ($index = $start; $index < $length; ++$index) {
        $character = $type[$index];
        if ($character === '<') { ++$depth; }
        elseif ($character === '>') { --$depth; }
        elseif ($character === ',' && $depth === 0) {
            $arguments[] = trim(substr($type, $start, $index - $start));
            $start = $index + 1;
        }
    }
    $arguments[] = trim(substr($type, $start, $length - $start));
    return $arguments;
}

function __doria_assertion_item_presentation(mixed $value, string $type): string
{
    if ($value === null) { return "null"; }
    $type = ltrim($type, '?');
    if ($type === 'uint64') { return sprintf('%u', $value); }
    if ($type === 'string') {
        $encoded = json_encode($value, JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_SLASHES);
        return $encoded === false ? '"<invalid string>"' : $encoded;
    }
    if (is_bool($value)) { return $value ? 'true' : 'false'; }
    if (is_float($value)) { return __doria_float_text($value, $type === 'float32' ? 32 : 64); }
    if (is_int($value)) { return __doria_display($value); }
    if ($value instanceof \UnitEnum) { return $type . '::' . $value->name; }
    return '<' . $type . '>';
}

function __doria_assertion_collection_presentation(mixed $value, string $type): string
{
    $count = __doria_assertion_collection_count($value);
    if ($type === 'Bytes') {
        $items = [];
        foreach ($value as $byte) {
            if (count($items) === 8) { break; }
            $items[] = sprintf('%02x', $byte);
        }
        $suffix = $count > 8 ? ' ...<truncated>' : '';
        return __doria_bound_assertion_text(
            'Bytes(length: ' . $count . ', hex: "' . implode(' ', $items) . $suffix . '")'
        );
    }
    if (str_starts_with($type, 'PriorityQueue<')) {
        return __doria_bound_assertion_text($type . '(count: ' . $count . ')');
    }

    $dictionary = str_starts_with($type, 'Dictionary<') ||
        str_starts_with($type, 'SortedDictionary<');
    $set = str_starts_with($type, 'Set<') || str_starts_with($type, 'SortedSet<');
    $typedArray = str_ends_with($type, '[]');
    $arguments = __doria_assertion_type_arguments($type);
    $keyType = $dictionary ? ($arguments[0] ?? 'mixed') : '';
    $valueType = $typedArray
        ? substr($type, 0, -2)
        : ($arguments[$dictionary ? 1 : 0] ?? 'mixed');
    $presentation = $typedArray
        ? '['
        : $type . '(count: ' . $count . ') ' . (($dictionary || $set) ? '{' : '[');
    $shown = 0;
    foreach ($value as $key => $item) {
        if ($shown === 8) { break; }
        if ($shown !== 0) { $presentation .= ', '; }
        if ($dictionary) {
            $presentation .= __doria_assertion_item_presentation($key, $keyType) . ' => ';
        }
        $presentation .= __doria_assertion_item_presentation($item, $valueType);
        ++$shown;
    }
    if ($count > 8) {
        if ($shown !== 0) { $presentation .= ', '; }
        $presentation .= '...<truncated>';
    }
    $presentation .= ($dictionary || $set) ? '}' : ']';
    return __doria_bound_assertion_text($presentation);
}

function __doria_assertion_string_difference(string $actual, string $expected, int $mode): string
{
    preg_match_all('/\X/u', $actual, $actualMatches);
    preg_match_all('/\X/u', $expected, $expectedMatches);
    $actualGraphemes = $actualMatches[0];
    $expectedGraphemes = $expectedMatches[0];
    if ($mode === 2) {
        $common = min(count($actualGraphemes), count($expectedGraphemes));
        $actualGraphemes = array_slice($actualGraphemes, count($actualGraphemes) - $common);
        $expectedGraphemes = array_slice($expectedGraphemes, count($expectedGraphemes) - $common);
    }
    $common = min(count($actualGraphemes), count($expectedGraphemes));
    $index = $common;
    for ($candidate = 0; $candidate < $common; ++$candidate) {
        if ($actualGraphemes[$candidate] !== $expectedGraphemes[$candidate]) {
            $index = $candidate;
            break;
        }
    }
    $relation = $mode === 1 ? 'Prefix' : ($mode === 2 ? 'Suffix' : 'Value');
    $actualText = __doria_assertion_presentation($actual, 'string');
    $expectedText = __doria_assertion_presentation($expected, 'string');
    $difference = 'First Differing Grapheme: ' . $index . "\n" .
        'Expected ' . $relation . ': ' . $expectedText . "\n" .
        'Actual ' . $relation . ': ' . $actualText . "\n" .
        'Expected Grapheme Length: ' . count($expectedMatches[0]) . "\n" .
        'Actual Grapheme Length: ' . count($actualMatches[0]);
    if (strlen($difference) <= 4096) { return $difference; }
    $marker = '...<truncated>';
    $prefix = substr($difference, 0, 4096 - strlen($marker));
    while ($prefix !== '' && preg_match('//u', $prefix) !== 1) {
        $prefix = substr($prefix, 0, -1);
    }
    return $prefix . $marker;
}

function __doria_assertion_decimal_add(string $left, string $right): string
{
    $carry = 0;
    $result = '';
    for ($leftIndex = strlen($left) - 1, $rightIndex = strlen($right) - 1;
        $leftIndex >= 0 || $rightIndex >= 0 || $carry !== 0;
        --$leftIndex, --$rightIndex
    ) {
        $sum = $carry + ($leftIndex >= 0 ? ord($left[$leftIndex]) - 48 : 0) +
            ($rightIndex >= 0 ? ord($right[$rightIndex]) - 48 : 0);
        $result = chr(48 + ($sum % 10)) . $result;
        $carry = intdiv($sum, 10);
    }
    return $result;
}

function __doria_assertion_count_difference(mixed $collection, int $expected): string
{
    $actual = __doria_assertion_collection_count($collection);
    $delta = $expected < 0 && $actual > PHP_INT_MAX + $expected
        ? __doria_assertion_decimal_add((string) $actual, substr((string) $expected, 1))
        : (string) ($actual - $expected);
    return "Expected Count: " . $expected . "\nActual Count: " . $actual . "\nDelta: " . $delta;
}

function __doria_assertion_bytes_difference(__DoriaBytes $actual, __DoriaBytes $expected): string
{
    $common = min(count($actual), count($expected));
    for ($index = 0; $index < $common; ++$index) {
        $actualByte = $actual->get($index, 0, 0, "");
        $expectedByte = $expected->get($index, 0, 0, "");
        if ($actualByte !== $expectedByte) {
            return "First Differing Byte: " . $index . "\nExpected Byte: " .
                sprintf('%02x', $expectedByte) . "\nActual Byte: " .
                sprintf('%02x', $actualByte);
        }
    }
    return "Expected Byte Length: " . count($expected) . "\nActual Byte Length: " .
        count($actual) . "\nDelta: " . (count($actual) - count($expected));
}

function __doria_write_error_outcome_v3(
    __DoriaCheckedError $caught,
    string $path,
    bool $withTransferProgress = false,
): bool
{
    $type = $caught->descriptor->typeName;
    $message = $caught->error()->message;
    $origin = $caught->origin;
    $known = $origin !== 0;
    [$sourcePath, $sourceText, $start, $end] = __doria_error_source_location($origin);
    $function = $known ? $caught->error()->__doriaErrorCallable() : "";
    $record = ($withTransferProgress ? "DORIAO5\0" : "DORIAO3\0") .
        pack("vV", $withTransferProgress ? 5 : 3, strlen($type)) .
        __doria_u64_le(strlen($message)) .
        pack("VVVC", strlen($sourcePath), strlen($sourceText), strlen($function), $known ? 1 : 0) .
        __doria_u64_le($start) . __doria_u64_le($end);
    if ($withTransferProgress) {
        $count = $caught->descriptor->hasTransferredByteCount
            ? $caught->error()->transferredByteCount : null;
        $value = $count ?? 0;
        $record .= pack("CV2", $count !== null ? 1 : 0,
            $value & 0xffffffff, ($value >> 32) & 0xffffffff);
    }
    $record .= $type . $message . $sourcePath . $sourceText . $function;
    return __doria_publish_outcome($path, $record);
}

function __doria_write_assertion_outcome_v4(
    __DoriaCheckedError $caught,
    array $facts,
    string $path,
): bool {
    [$matcher, $negated, $actualPresent, $actualType, $actualPresentation,
        $expectedPresent, $expectedType, $expectedPresentation,
        $differencePresent, $difference, $userMessagePresent, $userMessage] = $facts;
    $type = $caught->descriptor->typeName;
    $origin = $caught->origin;
    $known = $origin !== 0;
    [$sourcePath, $sourceText, $start, $end] = __doria_error_source_location($origin);
    $function = $known ? $caught->error()->__doriaErrorCallable() : "";
    if (strlen($type) > 4096 || strlen($matcher) > 64 ||
        strlen($actualType) > 4096 || strlen($actualPresentation) > 4096 ||
        strlen($expectedType) > 4096 || strlen($expectedPresentation) > 4096 ||
        strlen($difference) > 4096 || strlen($userMessage) > 65536 ||
        strlen($sourcePath) > 4096 || strlen($sourceText) > 4194304 ||
        strlen($function) > 1024
    ) {
        return false;
    }
    $record = "DORIAO4\0" . pack("vVVCVCCVV", 4, strlen($type), 70, 1,
        strlen($matcher), $negated ? 1 : 0, $actualPresent ? 1 : 0,
        strlen($actualType), strlen($actualPresentation)) .
        pack("CVVCVCVVVVC", $expectedPresent ? 1 : 0, strlen($expectedType),
            strlen($expectedPresentation), $differencePresent ? 1 : 0,
            strlen($difference), $userMessagePresent ? 1 : 0, strlen($userMessage),
            strlen($sourcePath), strlen($sourceText), strlen($function), $known ? 1 : 0) .
        __doria_u64_le($start) . __doria_u64_le($end) .
        pack("v", 0) . $type . $matcher . $actualType . $actualPresentation .
        $expectedType . $expectedPresentation . $difference . $userMessage .
        $sourcePath . $sourceText . $function;
    return __doria_publish_outcome($path, $record);
}

function __doria_report_unhandled_error(__DoriaCheckedError $caught): void
{
    $type = $caught->descriptor->typeName;
    $origin = $caught->origin;
    $site = __doria_error_site($origin);
    [$sourcePath] = __doria_error_source_location($origin);
    if (!$site["known"]) { $sourcePath = "<source unavailable>"; }
    $line = $site["line"];
    $error = $caught->error();
    $assertion = $type === "Doria\\Std\\Test\\AssertionError" &&
        method_exists($error, "__doriaAssertionFacts");
    if ($assertion) {
        $facts = $error->__doriaAssertionFacts();
        $v4 = getenv("DORIA_RUNTIME_OUTCOME_V4");
        if (is_string($v4) && __doria_write_assertion_outcome_v4($caught, $facts, $v4)) {
            $caught->dropError();
            exit(70);
        }
    }
    $v5 = getenv("DORIA_RUNTIME_OUTCOME_V5");
    if (!$assertion && is_string($v5) && __doria_write_error_outcome_v3($caught, $v5, true)) {
        $caught->dropError();
        exit(70);
    }
    $v3 = getenv("DORIA_RUNTIME_OUTCOME_V3");
    if (!$assertion && !is_string($v5) && is_string($v3) && __doria_write_error_outcome_v3($caught, $v3)) {
        $caught->dropError();
        exit(70);
    }
    if ($assertion && !is_string(getenv("DORIA_RUNTIME_OUTCOME_V4")) &&
        is_string($v3) && __doria_write_error_outcome_v3($caught, $v3)) {
        $caught->dropError();
        exit(70);
    }
    if ($assertion) {
        [, , $actualPresent, , $actualPresentation,
            $expectedPresent, , $expectedPresentation,
            $differencePresent, $difference] = $facts;
        $message = "Error[R1001]: Assertion Failed\n\nWhere\n" .
            $sourcePath . " · line " . $line . " · " . $error->__doriaErrorCallable() . "\n" .
            __doria_source_excerpt($site, "Assertion Failed Here") .
            ($expectedPresent ? "\n\nExpected\n  " . $expectedPresentation : "") .
            ($actualPresent ? "\n\nActual\n  " . $actualPresentation : "") .
            ($differencePresent ? "\n\nDifference\n  " . __doria_safe_error_message($difference) : "") .
            "\n\nWhy\n  " . __doria_safe_error_message($error->message) .
            "\n\nProcess Exited With Status 70\n";
        __doria_terminal_ending();
        @fwrite(__DORIA_STDERR, $message);
        $caught->dropError();
        exit(70);
    }
    global $__doria_io_message_vocabulary;
    $transferred = $caught->descriptor->hasTransferredByteCount
        ? $error->transferredByteCount : null;
    $progress = $transferred === null ? "" :
        "\n\n" . $__doria_io_message_vocabulary["progressHeading"] . "\n  " . $transferred;
    $message = "Error[R1000]: Unhandled " . $type . "\n\nWhere\n" .
        $sourcePath . " · line " . $line . " · " .
        $error->__doriaErrorCallable() . "\n" .
        __doria_source_excerpt($site, "This Error Was First Thrown Here") .
        $progress . "\n\nWhy\n  " .
        __doria_safe_error_message($error->message) .
        "\n\nProcess Exited With Status 70\n";
    __doria_terminal_ending();
    @fwrite(__DORIA_STDERR, $message);
    $caught->dropError();
    exit(70);
}

"#;

const PHP_STAGE26_COLLECTION_HELPERS: &str = r#"
abstract class __DoriaOrderedCollection implements Countable
{
    public function __construct(protected bool $unsigned = false) {}

    abstract public function clear(): void;
    abstract public function count(): int;
    abstract public function &place(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed;
    /** @return list<array{0: mixed, 1: mixed}> each element's key, or its position, and value in order */
    abstract public function pairs(): array;

    public function valueAt(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        return $this->place($position, $start, $end, $callable);
    }

    public function setAt(int $position, mixed $replacement, int $start = 0, int $end = 0, string $callable = "main"): void
    {
        $place = &$this->place($position, $start, $end, $callable);
        $previous = $place;
        $place = $replacement;
        __doria_drop_value($previous);
    }

    protected function requirePosition(int $position, int $start, int $end, string $callable): void
    {
        if ($position < 0 || $position >= $this->count()) {
            __doria_panic("P1310", $start, $end, null, $callable,
                ["index" => [1, $position], "length" => [2, $this->count()]]);
        }
    }

    protected function compare(mixed $left, mixed $right): int
    {
        if ($this->unsigned) { return ($left ^ PHP_INT_MIN) <=> ($right ^ PHP_INT_MIN); }
        if (is_string($left)) { return strcmp($left, $right); }
        if (is_bool($left)) { return ((int) $left) <=> ((int) $right); }
        return $left <=> $right;
    }

    protected static function releaseValuesInReverse(array &$values): void
    {
        $keys = array_keys($values);
        for ($index = count($keys) - 1; $index >= 0; --$index) {
            __doria_drop_value($values[$keys[$index]]);
            unset($values[$keys[$index]]);
        }
    }

    protected static function releasePairsInReverse(array &$pairs): void
    {
        $keys = array_keys($pairs);
        for ($index = count($keys) - 1; $index >= 0; --$index) {
            $key = $keys[$index];
            __doria_drop_value($pairs[$key][1]);
            __doria_drop_value($pairs[$key][0]);
            unset($pairs[$key][1]);
            unset($pairs[$key][0]);
            unset($pairs[$key]);
        }
    }
}

function __doria_assertion_collection_count(mixed $collection): int
{
    return is_array($collection) || $collection instanceof Countable
        ? count($collection) : $collection->count;
}

function __doria_collection_index_of(mixed $collection, mixed $value, ?callable $equals = null): ?int
{
    $index = 0;
    foreach ($collection as $candidate) {
        if ($equals === null ? __doria_equal($candidate, $value) : $equals($candidate, $value)) { return $index; }
        ++$index;
    }
    return null;
}

function __doria_primitive_set_from(array $source): array
{
    $seen = [];
    $result = [];
    foreach ($source as $value) {
        $key = is_string($value) ? "s:" . $value : (is_bool($value) ? "b:" . (int) $value : "i:" . $value);
        if (!isset($seen[$key])) { $seen[$key] = true; $result[] = $value; }
    }
    return $result;
}

function __doria_list_remove(array &$collection, mixed $value, ?callable $equals = null): bool
{
    $index = __doria_collection_index_of($collection, $value, $equals);
    if ($index === null) { return false; }
    $removed = array_splice($collection, $index, 1);
    __doria_drop_value($removed[0]);
    return true;
}

function __doria_assertion_collection_contains(mixed $collection, mixed $value, ?callable $equals = null): bool
{
    if ($collection instanceof __DoriaCoreCollection) { return $collection->contains($value); }
    if ($equals === null && !is_array($collection)) { return $collection->contains($value); }
    return __doria_collection_index_of($collection, $value, $equals) !== null;
}

function __doria_assertion_dictionary_has_key(mixed $collection, mixed $key): bool
{
    return is_array($collection)
        ? array_key_exists($key, $collection)
        : $collection->containsKey($key);
}

function __doria_assertion_dictionary_has_value(mixed $collection, mixed $value, ?callable $equals = null): bool
{
    if ($equals === null && !is_array($collection)) { return $collection->containsValue($value); }
    return __doria_collection_index_of($collection, $value, $equals) !== null;
}

final class SortedDictionary extends __DoriaOrderedCollection implements ArrayAccess, IteratorAggregate
{
    private array $entries = [];

    public static function from(array $source, bool $unsigned = false, ?callable $duplicate = null): self
    {
        $result = new self($unsigned);
        try {
            foreach ($source as $key => $value) {
                $result->entries[] = [$key, $duplicate === null ? $value : $duplicate($value)];
            }
            usort($result->entries, fn($left, $right) => $result->compare($left[0], $right[0]));
        } catch (__DoriaCheckedError $error) {
            $result->clear();
            __doria_rethrow_checked_error($error);
        }
        return $result;
    }

    public static function fromPairs(array $pairs, bool $unsigned = false): self
    {
        $result = new self($unsigned);
        foreach ($pairs as $pair) { $result->set($pair[0], $pair[1]); }
        return $result;
    }

    private function locate(mixed $key): array
    {
        $low = 0;
        $high = count($this->entries);
        while ($low < $high) {
            $middle = $low + intdiv($high - $low, 2);
            $order = $this->compare($this->entries[$middle][0], $key);
            if ($order < 0) { $low = $middle + 1; }
            elseif ($order > 0) { $high = $middle; }
            else { return [true, $middle]; }
        }
        return [false, $low];
    }

    public function set(mixed $key, mixed $value): void
    {
        [$found, $index] = $this->locate($key);
        if ($found) { $this->entries[$index][1] = $value; return; }
        array_splice($this->entries, $index, 0, [[$key, $value]]);
    }

    public function get(mixed $key): mixed
    {
        [$found, $index] = $this->locate($key);
        return $found ? $this->entries[$index][1] : null;
    }

    public function __doriaBorrowCell(mixed $key, int $start, int $end, string $callable, bool $optional = false): __DoriaCell
    {
        [$found, $index] = $this->locate($key);
        if (!$found && $optional) { return new __DoriaCell(null); }
        if (!$found) { __doria_panic('P1312', $start, $end, null, $callable); }
        return __DoriaCell::borrowed($this->entries[$index][1]);
    }

    public function containsKey(mixed $key): bool { return $this->locate($key)[0]; }

    public function containsValue(mixed $value): bool
    {
        foreach ($this->entries as $entry) {
            if ($entry[1] === $value) { return true; }
        }
        return false;
    }

    public function remove(mixed $key): mixed
    {
        [$found, $index] = $this->locate($key);
        if (!$found) { return null; }
        $value = $this->entries[$index][1];
        array_splice($this->entries, $index, 1);
        return $value;
    }

    public function clear(): void
    {
        $entries = $this->entries;
        $this->entries = [];
        self::releasePairsInReverse($entries);
    }

    public function __get(string $name): mixed
    {
        if ($name === 'count') { return count($this->entries); }
        if ($name === 'isEmpty') { return count($this->entries) === 0; }
        if ($name === 'keys' || $name === 'values') {
            $projection = [];
            $index = $name === 'keys' ? 0 : 1;
            foreach ($this->entries as $entry) { $projection[] = $entry[$index]; }
            return $projection;
        }
        return null;
    }

    public function offsetExists(mixed $offset): bool { return $this->containsKey($offset); }
    public function offsetGet(mixed $offset): mixed
    {
        [$found, $index] = $this->locate($offset);
        if (!$found) { __doria_panic('P1312', 0, 0); }
        return $this->entries[$index][1];
    }
    public function offsetSet(mixed $offset, mixed $value): void { $this->set($offset, $value); }
    public function offsetUnset(mixed $offset): void { $this->remove($offset); }

    public function &getIterator(): Traversable
    {
        foreach ($this->entries as $index => $entry) {
            yield $entry[0] => $this->entries[$index][1];
        }
    }

    // Positional access, as PHP output from MIR reads and writes elements
    // by their position in the collection's order.
    public function count(): int { return count($this->entries); }
    public function pairs(): array { return $this->entries; }
    public function keyAt(int $position): mixed { return $this->entries[$position][0]; }
    public function &place(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        $this->requirePosition($position, $start, $end, $callable);
        return $this->entries[$position][1];
    }
    public function &placeOf(mixed $key, int $start, int $end, string $callable): mixed
    {
        [$found, $index] = $this->locate($key);
        if (!$found) { __doria_panic('P1312', $start, $end, null, $callable); }
        return $this->entries[$index][1];
    }
    public function take(mixed $key, int $start, int $end, string $callable): mixed
    {
        [$found, $index] = $this->locate($key);
        if (!$found) { __doria_panic('P1312', $start, $end, null, $callable); }
        return array_splice($this->entries, $index, 1)[0][1];
    }
    public function takeAt(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        $this->requirePosition($position, $start, $end, $callable);
        return array_splice($this->entries, $position, 1)[0][1];
    }
    public function initialize(mixed $key, mixed $value): void { $this->entries[] = [$key, $value]; }
    public function finish(): self
    {
        usort($this->entries, fn($left, $right) => $this->compare($left[0], $right[0]));
        return $this;
    }
}

final class SortedSet extends __DoriaOrderedCollection implements IteratorAggregate
{
    private array $values = [];

    public static function from(array $source, bool $unsigned = false): self
    {
        $result = new self($unsigned);
        foreach ($source as $value) { $result->add($value); }
        return $result;
    }

    private function locate(mixed $value): array
    {
        $low = 0;
        $high = count($this->values);
        while ($low < $high) {
            $middle = $low + intdiv($high - $low, 2);
            $order = $this->compare($this->values[$middle], $value);
            if ($order < 0) { $low = $middle + 1; }
            elseif ($order > 0) { $high = $middle; }
            else { return [true, $middle]; }
        }
        return [false, $low];
    }

    public function add(mixed $value): bool
    {
        [$found, $index] = $this->locate($value);
        if ($found) { return false; }
        array_splice($this->values, $index, 0, [$value]);
        return true;
    }

    public function remove(mixed $value): bool
    {
        [$found, $index] = $this->locate($value);
        if (!$found) { return false; }
        array_splice($this->values, $index, 1);
        return true;
    }

    public function contains(mixed $value): bool { return $this->locate($value)[0]; }

    public function clear(): void
    {
        $values = $this->values;
        $this->values = [];
        self::releaseValuesInReverse($values);
    }

    private function algebra(self $other, string $operation): self
    {
        $result = new self($this->unsigned);
        foreach ($this->values as $value) {
            if ($operation === 'union' || ($operation === 'intersect') === $other->contains($value)) {
                $result->add($value);
            }
        }
        if ($operation === 'union') {
            foreach ($other->values as $value) { $result->add($value); }
        }
        return $result;
    }

    public function union(self $other): self { return $this->algebra($other, 'union'); }
    public function intersect(self $other): self { return $this->algebra($other, 'intersect'); }
    public function difference(self $other): self { return $this->algebra($other, 'difference'); }
    public function __get(string $name): mixed
    {
        if ($name === 'count') { return count($this->values); }
        if ($name === 'isEmpty') { return count($this->values) === 0; }
        if ($name === 'first') { return $this->values[0] ?? null; }
        if ($name === 'last') {
            return $this->values ? $this->values[count($this->values) - 1] : null;
        }
        return null;
    }
    public function __doriaBorrowElementCell(string $member): __DoriaCell
    {
        if (!$this->values) { return new __DoriaCell(null); }
        $index = $member === 'last' ? array_key_last($this->values) : array_key_first($this->values);
        return __DoriaCell::borrowed($this->values[$index]);
    }
    public function getIterator(): Traversable { yield from $this->values; }

    // Positional access, as PHP output from MIR reads and writes elements
    // by their position in the collection's order.
    public function count(): int { return count($this->values); }
    public function pairs(): array
    {
        $pairs = [];
        foreach ($this->values as $position => $value) { $pairs[] = [$position, $value]; }
        return $pairs;
    }
    public function &place(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        $this->requirePosition($position, $start, $end, $callable);
        return $this->values[$position];
    }
    public function takeAt(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        $this->requirePosition($position, $start, $end, $callable);
        return array_splice($this->values, $position, 1)[0];
    }
    public function initialize(mixed $key, mixed $value): void { $this->values[] = $value; }
    public function finish(): self
    {
        usort($this->values, fn($left, $right) => $this->compare($left, $right));
        return $this;
    }
}

final class PriorityQueue extends __DoriaOrderedCollection
{
    private array $heap = [];
    public static function from(array $source, bool $unsigned = false): self
    {
        $result = new self($unsigned);
        $result->heap = array_values($source);
        for ($root = intdiv(count($result->heap), 2) - 1; $root >= 0; --$root) {
            $result->siftDown($root);
        }
        return $result;
    }
    private function siftDown(int $parent): void
    {
        $length = count($this->heap);
        while (($left = $parent * 2 + 1) < $length) {
            $right = $left + 1;
            $child = $right < $length && $this->compare($this->heap[$right], $this->heap[$left]) < 0
                ? $right : $left;
            if ($this->compare($this->heap[$parent], $this->heap[$child]) <= 0) { return; }
            [$this->heap[$parent], $this->heap[$child]] = [$this->heap[$child], $this->heap[$parent]];
            $parent = $child;
        }
    }
    public function push(mixed $value): void
    {
        $this->heap[] = $value;
        $child = count($this->heap) - 1;
        while ($child > 0) {
            $parent = intdiv($child - 1, 2);
            if ($this->compare($this->heap[$parent], $this->heap[$child]) <= 0) { break; }
            [$this->heap[$parent], $this->heap[$child]] = [$this->heap[$child], $this->heap[$parent]];
            $child = $parent;
        }
    }
    public function pop(): mixed
    {
        if (!$this->heap) { return null; }
        $value = $this->heap[0];
        $last = array_pop($this->heap);
        if ($this->heap) { $this->heap[0] = $last; $this->siftDown(0); }
        return $value;
    }
    public function contains(mixed $value): bool
    {
        foreach ($this->heap as $candidate) {
            if ($candidate === $value) { return true; }
        }
        return false;
    }
    public function clear(): void
    {
        $heap = $this->heap;
        $this->heap = [];
        self::releaseValuesInReverse($heap);
    }
    public function __get(string $name): mixed
    {
        if ($name === 'count') { return count($this->heap); }
        if ($name === 'isEmpty') { return count($this->heap) === 0; }
        if ($name === 'peek') { return $this->heap[0] ?? null; }
        return null;
    }
    public function __doriaBorrowElementCell(string $member): __DoriaCell
    {
        return $this->heap ? __DoriaCell::borrowed($this->heap[0]) : new __DoriaCell(null);
    }

    // Positional access, as PHP output from MIR reads and writes elements
    // by their position in the collection's order.
    // The heap's first element is its least; its order is the sorted order.
    public function count(): int { return count($this->heap); }
    public function pairs(): array
    {
        $values = $this->heap;
        usort($values, fn($left, $right) => $this->compare($left, $right));
        $pairs = [];
        foreach ($values as $position => $value) { $pairs[] = [$position, $value]; }
        return $pairs;
    }
    public function &place(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        $this->requirePosition($position, $start, $end, $callable);
        return $this->heap[$position];
    }
    public function initialize(mixed $key, mixed $value): void { $this->heap[] = $value; }
    public function finish(): self
    {
        for ($root = intdiv(count($this->heap), 2) - 1; $root >= 0; --$root) { $this->siftDown($root); }
        return $this;
    }
}

final class Deque extends __DoriaOrderedCollection implements IteratorAggregate
{
    private array $values = [];
    private int $head = 0;
    private int $count = 0;
    private int $capacity = 4;
    public static function from(array $source, ?callable $duplicate = null): self
    {
        $result = new self();
        try {
            foreach ($source as $value) { $result->pushBack($duplicate === null ? $value : $duplicate($value)); }
        } catch (__DoriaCheckedError $error) {
            $result->clear();
            __doria_rethrow_checked_error($error);
        }
        return $result;
    }
    private function grow(): void
    {
        $next = [];
        for ($index = 0; $index < $this->count; ++$index) {
            $next[$index] = $this->values[($this->head + $index) % $this->capacity];
        }
        $this->values = $next;
        $this->head = 0;
        $this->capacity *= 2;
    }
    public function pushBack(mixed $value): void
    {
        if ($this->count === $this->capacity) { $this->grow(); }
        $this->values[($this->head + $this->count) % $this->capacity] = $value;
        ++$this->count;
    }
    public function pushFront(mixed $value): void
    {
        if ($this->count === $this->capacity) { $this->grow(); }
        $this->head = ($this->head + $this->capacity - 1) % $this->capacity;
        $this->values[$this->head] = $value;
        ++$this->count;
    }
    public function popFront(): mixed
    {
        if ($this->count === 0) { return null; }
        $value = $this->values[$this->head];
        unset($this->values[$this->head]);
        $this->head = ($this->head + 1) % $this->capacity;
        --$this->count;
        return $value;
    }
    public function popBack(): mixed
    {
        if ($this->count === 0) { return null; }
        $index = ($this->head + $this->count - 1) % $this->capacity;
        $value = $this->values[$index];
        unset($this->values[$index]);
        --$this->count;
        return $value;
    }
    public function contains(mixed $value): bool
    {
        for ($offset = 0; $offset < $this->count; ++$offset) {
            if ($this->values[($this->head + $offset) % $this->capacity] === $value) {
                return true;
            }
        }
        return false;
    }
    public function clear(): void
    {
        $values = $this->values;
        $head = $this->head;
        $count = $this->count;
        $capacity = $this->capacity;
        $this->values = [];
        $this->head = 0;
        $this->count = 0;
        for ($offset = $count - 1; $offset >= 0; --$offset) {
            __doria_drop_value($values[($head + $offset) % $capacity]);
            unset($values[($head + $offset) % $capacity]);
        }
    }
    public function __get(string $name): mixed
    {
        if ($name === 'count') { return $this->count; }
        if ($name === 'isEmpty') { return $this->count === 0; }
        if ($name === 'peekFront') { return $this->count ? $this->values[$this->head] : null; }
        if ($name === 'peekBack') {
            return $this->count ? $this->values[($this->head + $this->count - 1) % $this->capacity] : null;
        }
        return null;
    }
    public function __doriaBorrowElementCell(string $member): __DoriaCell
    {
        if ($this->count === 0) { return new __DoriaCell(null); }
        $index = $member === 'peekBack' ? ($this->head + $this->count - 1) % $this->capacity : $this->head;
        return __DoriaCell::borrowed($this->values[$index]);
    }
    public function &getIterator(): Traversable
    {
        for ($offset = 0; $offset < $this->count; ++$offset) {
            $index = ($this->head + $offset) % $this->capacity;
            yield $offset => $this->values[$index];
        }
    }

    // Positional access, as PHP output from MIR reads and writes elements
    // by their position in the collection's order.
    public function count(): int { return $this->count; }
    public function pairs(): array
    {
        $pairs = [];
        for ($offset = 0; $offset < $this->count; ++$offset) {
            $pairs[] = [$offset, $this->values[($this->head + $offset) % $this->capacity]];
        }
        return $pairs;
    }
    public function &place(int $position, int $start = 0, int $end = 0, string $callable = "main"): mixed
    {
        $this->requirePosition($position, $start, $end, $callable);
        return $this->values[($this->head + $position) % $this->capacity];
    }
    public function initialize(mixed $key, mixed $value): void { $this->pushBack($value); }
}

"#;

const PHP_CLOSURE_BASE_RUNTIME: &str = r#"
$__doria_panicking = false;
$__doria_shutting_down = false;
register_shutdown_function(static function (): void {
    global $__doria_shutting_down;
    $__doria_shutting_down = true;
});

function __doria_cleanup_enabled(): bool
{
    global $__doria_panicking, $__doria_shutting_down;
    // Host shutdown may reclaim leaked graphs, but must not execute Doria drops.
    return !$__doria_panicking && !$__doria_shutting_down;
}

interface __DoriaFunctionValue
{
    public function __doriaDrop(): void;
}

interface __DoriaOwnedObject {}

/** An interface value of a value that is not an object: dropping it drops the value. */
interface __DoriaValueView
{
    public function __doriaDrop(): void;
}

interface __DoriaManagedCopy
{
    public function __doriaCopy(): mixed;
    public function __doriaRelease(): void;
}

function __doria_copy_value(mixed $value): mixed
{
    return $value instanceof __DoriaManagedCopy ? $value->__doriaCopy() : $value;
}

function __doria_begin_destroy(object $value, string $class): bool
{
    if (!__doria_cleanup_enabled()) { return false; }
    static $destroyed;
    $destroyed ??= new WeakMap();
    $completed = $destroyed[$value] ?? [];
    if (isset($completed[$class])) { return false; }
    $completed[$class] = true;
    $destroyed[$value] = $completed;
    return true;
}

class __DoriaCell
{
    public bool $live = true;
    public bool $borrowed = false;

    public function __construct(public mixed $value)
    {
    }

    // The checker owns access and lifetime permission. This private backend
    // reference transports that exact slot; it is neither an owner nor a copy.
    public static function borrowed(mixed &$slot): self
    {
        $cell = new self(null);
        $cell->value =& $slot;
        $cell->borrowed = true;
        return $cell;
    }

    public function __doriaProjectCell(): self
    {
        return $this->value instanceof __DoriaMixedValue
            ? self::borrowed($this->value->value()) : $this;
    }

    public function __doriaIsPresent(): bool
    {
        return $this->value !== null;
    }

    public function __doriaDropValue(): void
    {
        __doria_drop_value($this->value);
    }

    public function __doriaLoadFields(): void
    {
        __DoriaValueResult::clear();
        $value = $this->value;
        if ($value !== null) { $value->__doriaPublishFields(); }
    }

    public function __doriaStoreFields(): void
    {
        $value = __DoriaValueResult::boxed();
        __DoriaValueResult::clear();
        $this->value = $value;
        $this->live = true;
    }
}

function __doria_project_cell(__DoriaCell $cell): __DoriaCell
{
    return $cell->__doriaProjectCell();
}

function __doria_take_cell(__DoriaCell $cell): mixed
{
    if ($cell->borrowed) {
        throw new LogicException("compiler invariant violated: borrowed Doria place was moved");
    }
    if (!$cell->live) {
        throw new LogicException("compiler invariant violated: moved Doria place was used");
    }
    $value = $cell->value;
    $cell->value = null;
    $cell->live = false;
    return $value;
}

// Moves a value out of a variable, which no longer holds it: a later drop
// of the variable finds nothing to drop.
function __doria_take(mixed &$place): mixed
{
    $value = $place;
    $place = null;
    return $value;
}

function __doria_drop_value(mixed &$value): void
{
    if (!__doria_cleanup_enabled()) { return; }
    if ($value instanceof __DoriaMixedValue && $value->counted()) {
        $value->release();
    } elseif ($value instanceof __DoriaMixedValue) {
        $payload = $value->value();
        __doria_drop_value($payload);
    } elseif ($value instanceof __DoriaFunctionValue) {
        $value->__doriaDrop();
    } elseif ($value instanceof __DoriaCell) {
        __doria_drop_cell($value);
    } elseif ($value instanceof __DoriaSharedHandle) {
        $value->drop();
    } elseif ($value instanceof __DoriaOrderedCollection) {
        $value->clear();
    } elseif ($value instanceof __DoriaValueView) {
        $value->__doriaDrop();
    } elseif ($value instanceof __DoriaManagedCopy) {
        $value->__doriaRelease();
    } elseif ($value instanceof __DoriaOwnedObject) {
        $value->__destruct();
    } elseif (is_array($value)) {
        foreach (array_reverse(array_keys($value)) as $key) {
            __doria_drop_value($value[$key]);
            unset($value[$key]);
        }
    }
    $value = null;
}

function __doria_drop_cell(__DoriaCell $cell): void
{
    if (!$cell->live) { return; }
    $cell->live = false;
    if ($cell->borrowed) { return; }
    $cell->__doriaDropValue();
}

function __doria_replace_cell(__DoriaCell $cell, mixed $replacement): void
{
    $previous = $cell->live ? $cell->value : null;
    $cell->value = $replacement;
    $cell->live = true;
    __doria_drop_value($previous);
}

function __doria_collection_index(array|SortedDictionary $values, int|string $key, bool $dictionary, int $start, int $end, string $callable): mixed
{
    if ($values instanceof SortedDictionary) {
        if (!$values->containsKey($key)) { __doria_panic("P1312", $start, $end, null, $callable); }
        return $values->get($key);
    }
    if (!array_key_exists($key, $values)) {
        __doria_panic($dictionary ? "P1312" : "P1310", $start, $end, null, $callable,
            $dictionary ? [] : ["index" => [1, $key], "length" => [2, count($values)]]);
    }
    return $values[$key];
}

function __doria_collection_cell(__DoriaCell $owner, int|string $key, bool $dictionary, int $start, int $end, string $callable): __DoriaCell
{
    if (!$owner->live) {
        throw new LogicException("compiler invariant violated: moved Doria collection was borrowed");
    }
    if (!array_key_exists($key, $owner->value)) {
        __doria_panic($dictionary ? "P1312" : "P1310", $start, $end, null, $callable,
            $dictionary ? [] : ["index" => [1, $key], "length" => [2, count($owner->value)]]);
    }
    return __DoriaCell::borrowed($owner->value[$key]);
}

function __doria_collection_optional_cell(__DoriaCell $owner, string $member, int|string|null $key): __DoriaCell
{
    if (!$owner->live) {
        throw new LogicException("compiler invariant violated: moved Doria collection was borrowed");
    }
    if ($owner->value === null || $owner->value === []) { return new __DoriaCell(null); }
    if ($member !== 'get') {
        $key = $member === 'last' ? array_key_last($owner->value) : array_key_first($owner->value);
    }
    return array_key_exists($key, $owner->value) ? __DoriaCell::borrowed($owner->value[$key]) : new __DoriaCell(null);
}

function __doria_list_remove_at(__DoriaCell $owner, int $index, int $start, int $end, string $callable): mixed
{
    if (!$owner->live) {
        throw new LogicException("compiler invariant violated: moved Doria collection was borrowed");
    }
    if (!array_key_exists($index, $owner->value)) {
        __doria_panic("P1310", $start, $end, null, $callable,
            ["index" => [1, $index], "length" => [2, count($owner->value)]]);
    }
    $removed = array_splice($owner->value, $index, 1);
    return $removed[0];
}

function __doria_list_insert_at(__DoriaCell $owner, int $index, mixed $value, int $start, int $end, string $callable): void
{
    if (!$owner->live) {
        throw new LogicException("compiler invariant violated: moved Doria collection was borrowed");
    }
    if ($index < 0 || $index > count($owner->value)) {
        __doria_panic("P1310", $start, $end, null, $callable,
            ["index" => [1, $index], "length" => [2, count($owner->value)]]);
    }
    array_splice($owner->value, $index, 0, [$value]);
}

function __doria_dictionary_get(?array $values, int|string $key): mixed
{
    return $values[$key] ?? null;
}

function __doria_list_pop(__DoriaCell $owner): mixed
{
    if (!$owner->live) {
        throw new LogicException("compiler invariant violated: moved Doria collection was borrowed");
    }
    return array_pop($owner->value);
}

function __doria_dictionary_remove(__DoriaCell $owner, int|string $key): mixed
{
    if (!$owner->live) {
        throw new LogicException("compiler invariant violated: moved Doria collection was borrowed");
    }
    $removed = $owner->value[$key] ?? null;
    unset($owner->value[$key]);
    return $removed;
}

function __doria_collection_set(array|SortedDictionary &$values, int|string $key, mixed $replacement, bool $dictionary, int $start, int $end, string $callable): void
{
    if ($values instanceof SortedDictionary) {
        $previous = $values->get($key);
        $values->set($key, $replacement);
        __doria_drop_value($previous);
        return;
    }
    if (!$dictionary && !array_key_exists($key, $values)) {
        __doria_panic("P1310", $start, $end, null, $callable, ["index" => [1, $key], "length" => [2, count($values)]]);
    }
    $previous = $values[$key] ?? null;
    $values[$key] = $replacement;
    __doria_drop_value($previous);
}

"#;

/// The PHP text of a program, for inspection. Deployable PHP output that
/// needs the shared runtime or a native companion library comes from
/// [`generate_artifact`] and is published with `backend::publish_output`.
pub fn generate(program: &mir::Program) -> Result<String, BackendError> {
    match generate_artifact(program, &crate::native_link::NativeLinking::default())? {
        BackendOutput::Text { contents, .. }
        | BackendOutput::TextWithRuntime { contents, .. }
        | BackendOutput::TextWithCompanion { contents, .. } => Ok(contents),
        _ => unreachable!("PHP output is always text"),
    }
}

/// PHP output of a validated MIR program. A program with unsafe regions runs
/// them in its native companion library, built with `linking` (Decision
/// 0148 section 23).
pub fn generate_artifact(
    program: &mir::Program,
    linking: &crate::native_link::NativeLinking,
) -> Result<BackendOutput, BackendError> {
    // A program with unsafe regions runs them in its native companion
    // library, which links the shared runtime (Decision 0148 section 23).
    // The companion reports the foreign values it cannot carry first.
    let companion = companion::Sites::build(program)?;
    let sites = RefCell::new(diagnostic_sites::Sites::default());
    let text = from_mir::emit(program, &sites).map_err(|gap| match gap {
        from_mir::Gap::NotYetCovered(construct) => {
            BackendError::new(format!("PHP output does not write {construct} yet"))
        }
        from_mir::Gap::Unsupported(diagnostic) => BackendError::from_diagnostics(vec![*diagnostic]),
        from_mir::Gap::Malformed(message) => BackendError::new(format!(
            "backend emission failure: malformed MIR: {message}"
        )),
    })?;
    let runtime =
        (text.native_standard_io || native_runtime::required(program) || companion.is_some())
            .then(crate::runtime_artifact::shared_runtime_dependency)
            .transpose()?;

    let mut output = String::from(
        "<?php\n\n// Decision 0148 section 21: a standard stream the process started without\n// is the null device, so writing discards, reading reports end of input and\n// no file the program opens takes its place. Before this runs PHP and its\n// extensions open descriptors of their own (scripts, the random device,\n// OPcache's lock, an extension's eventfd), each on the lowest free one, so a\n// standard descriptor that holds one of them was absent at start. Every\n// standard descriptor is judged before any is filled: filling one opens the\n// null device on the lowest free descriptor, which can be a later standard\n// one.\nfunction __doria_standard_stream_present(int $descriptor): bool\n{\n    $probe = @fopen('php://fd/' . $descriptor, 'rb');\n    if ($probe === false) { return false; }\n    $stat = @fstat($probe);\n    fclose($probe);\n    if ($stat === false) { return true; }\n    foreach ([...get_included_files(), '/dev/urandom', '/dev/random'] as $file) {\n        $script = @stat($file);\n        if ($script !== false && $stat['dev'] === $script['dev'] && $stat['ino'] === $script['ino']) {\n            return false;\n        }\n    }\n    // Linux shows each descriptor's flags. Exec closes every close-on-exec\n    // descriptor, so a standard one that carries the flag was opened after\n    // start, by PHP or an extension.\n    $info = @file_get_contents('/proc/self/fdinfo/' . $descriptor);\n    if ($info !== false) {\n        return preg_match('/^flags:\\s+([0-7]+)/m', $info, $flags) !== 1\n            || (octdec($flags[1]) & 02000000) === 0;\n    }\n    // Elsewhere PHP sees no flags. OPcache's lock is the one descriptor PHP\n    // opens at start that shows by its shape: an unlinked, empty regular file\n    // while OPcache runs.\n    $enabled = static fn (string $name): bool => filter_var(ini_get($name), FILTER_VALIDATE_BOOL);\n    return !(extension_loaded('Zend OPcache') && $enabled('opcache.enable')\n        && (PHP_SAPI !== 'cli' || $enabled('opcache.enable_cli'))\n        && $stat['nlink'] === 0 && $stat['size'] === 0 && ($stat['mode'] & 0170000) === 0100000);\n}\n\n/** @return array{0: resource, 1: resource, 2: resource} */\nfunction __doria_standard_streams(): array\n{\n    global $__doria_reserved_streams, $__doria_absent_streams;\n    $present = [];\n    foreach ([0, 1, 2] as $descriptor) {\n        $present[$descriptor] = __doria_standard_stream_present($descriptor);\n    }\n    $null = PHP_OS_FAMILY === 'Windows' ? 'NUL' : '/dev/null';\n    // Opening takes the lowest free descriptor, so each closed standard one\n    // is filled before any file the program opens.\n    foreach ([0, 1, 2] as $descriptor) {\n        for ($attempt = 0; $attempt < 3; $attempt++) {\n            $open = @fopen('php://fd/' . $descriptor, 'rb');\n            if ($open !== false) { fclose($open); break; }\n            $__doria_reserved_streams[] = fopen($null, 'r+b');\n        }\n    }\n    $streams = [];\n    foreach ([[0, 'STDIN', 'rb'], [1, 'STDOUT', 'wb'], [2, 'STDERR', 'wb']] as [$descriptor, $name, $mode]) {\n        if ($present[$descriptor] && defined($name)) {\n            $streams[] = constant($name);\n            continue;\n        }\n        // The shared runtime gives the null device only to a stream absent now.\n        if (!$present[$descriptor]) { $__doria_absent_streams |= 1 << $descriptor; }\n        $streams[] = fopen($null, $mode);\n    }\n    return $streams;\n}\n\n$__doria_reserved_streams = [];\n$__doria_absent_streams = 0;\n[$__doria_stdin, $__doria_stdout, $__doria_stderr] = __doria_standard_streams();\ndefine('__DORIA_STDIN', $__doria_stdin);\ndefine('__DORIA_STDOUT', $__doria_stdout);\ndefine('__DORIA_STDERR', $__doria_stderr);\nunset($__doria_stdin, $__doria_stdout, $__doria_stderr);\n\ninterface __DoriaDisplayable\n{\n    public function toString(): string;\n}\n\ninterface __DoriaValueEquatable\n{\n    public function __doriaEquals(mixed $other): bool;\n}\n\n// A mixed value: its type tag and its payload. A counted box shares its\n// payload among copies of the value: each owning copy holds one claim, the\n// last claim drops a payload the box owns, and only that claim may take it.\nfinal class __DoriaMixedValue\n{\n    private int $claims = 1;\n\n    public function __construct(\n        private readonly string $typeTag,\n        private mixed $value,\n        private readonly bool $counted = false,\n        private bool $payloadOwned = false,\n    ) {\n    }\n\n    public function is(string $typeTag): bool { return $this->typeTag === $typeTag; }\n    public function tag(): string { return $this->typeTag; }\n    public function &value(): mixed { return $this->value; }\n    public function counted(): bool { return $this->counted; }\n\n    public function claim(): self\n    {\n        ++$this->claims;\n        return $this;\n    }\n\n    public function release(): void\n    {\n        $claims = $this->claims;\n        if ($claims === 0) { return; }\n        $this->claims = $claims - 1;\n        if ($claims === 1 && $this->payloadOwned) {\n            $this->payloadOwned = false;\n            $payload = $this->value;\n            $this->value = null;\n            __doria_drop_value($payload);\n        }\n    }\n\n    public function take(): mixed\n    {\n        $claims = $this->claims;\n        if ($claims !== 0) { $this->claims = $claims - 1; }\n        if ($claims !== 1 || !$this->payloadOwned) { __doria_panic_at_current_site(\"P1321\"); }\n        $this->payloadOwned = false;\n        return $this->value;\n    }\n}\n\nfunction __doria_box_mixed(string $typeTag, mixed $value): __DoriaMixedValue\n{\n    if ($typeTag === 'float32') { $value = unpack('G', pack('G', $value))[1]; }\n    return new __DoriaMixedValue($value === null ? 'null' : $typeTag, $value);\n}\n\nfunction __doria_mixed_is(mixed $value, string $typeTag): bool\n{\n    return $value instanceof __DoriaMixedValue && $value->is($typeTag);\n}\n\nfunction __doria_mixed_value(mixed $value): mixed\n{\n    return $value instanceof __DoriaMixedValue ? $value->value() : $value;\n}\n\nfunction __doria_equal(mixed $left, mixed $right): bool\n{\n    if ($left instanceof __DoriaValueEquatable) { return $left->__doriaEquals($right); }\n    if ($right instanceof __DoriaValueEquatable) { return $right->__doriaEquals($left); }\n    return $left === $right;\n}\n\nfunction __doria_display(string|int|float|bool|__DoriaDisplayable $value): string\n{\n    if ($value instanceof __DoriaDisplayable) { return $value->toString(); }\n    if (is_bool($value)) { return $value ? 'true' : 'false'; }\n    if (is_float($value)) { throw new LogicException(\"compiler float display has no width\"); }\n    return (string) $value;\n}\n\nfunction __doria_less(string|int|float|bool $left, string|int|float|bool $right): bool\n{\n    if (is_string($left) && is_string($right)) { return strcmp($left, $right) < 0; }\n    return $left < $right;\n}\n\nfunction __doria_less_equal(string|int|float|bool $left, string|int|float|bool $right): bool\n{\n    if (is_string($left) && is_string($right)) { return strcmp($left, $right) <= 0; }\n    return $left <= $right;\n}\n\nfunction __doria_greater(string|int|float|bool $left, string|int|float|bool $right): bool\n{\n    if (is_string($left) && is_string($right)) { return strcmp($left, $right) > 0; }\n    return $left > $right;\n}\n\nfunction __doria_greater_equal(string|int|float|bool $left, string|int|float|bool $right): bool\n{\n    if (is_string($left) && is_string($right)) { return strcmp($left, $right) >= 0; }\n    return $left >= $right;\n}\n\n",
    );
    value_result::emit_runtime(&mut output);
    output.push_str(
        "function __doria_box_nullable_mixed(string $typeTag, mixed $value): mixed\n{\n    return $value === null ? null : __doria_box_mixed($typeTag, $value);\n}\n\n",
    );
    output.push_str(PHP_ERROR_CONTRACT);
    if !program.error_descriptors.is_empty() {
        output.push_str(PHP_CHECKED_ERROR_HELPERS);
    }
    output.push_str(PHP_STAGE26_COLLECTION_HELPERS);
    output.push_str(core_collection::RUNTIME);
    output.push_str(from_mir::RUNTIME);
    output.push_str(from_mir::collections::RUNTIME);
    output.push_str(from_mir::mixed::RUNTIME);
    if let Some(runtime) = &runtime {
        native_runtime::emit(&mut output, program, runtime);
    }
    if let Some(sites) = &companion {
        companion::emit_runtime(&mut output, sites)?;
    }
    standard_io::emit_runtime(&mut output, runtime.is_some());
    bytes::emit_runtime(&mut output, runtime.is_some());
    output.push_str(integers::RUNTIME);
    output.push_str(numeric_place::RUNTIME);
    output.push_str(float_text::RUNTIME);
    streams::emit_runtime(
        &mut output,
        program
            .classes
            .iter()
            .any(|class| class.declaration_name == crate::compiler_known_stream::CHILD),
    );
    output.push_str(PHP_CLOSURE_BASE_RUNTIME);
    output.push_str(term::RUNTIME);
    value_result::emit_region_runtime(&mut output);
    output.push_str(shared::RUNTIME);
    output.push_str("$__doria_sources = [\n");
    if program.sources.is_empty() {
        output.push_str(&format!(
            "    0 => [{}, hex2bin({})],\n",
            emit_php_string_literal(&program.source.path),
            emit_php_string_literal(&hex_bytes(program.source.text.as_bytes())),
        ));
    } else {
        let mut sources = program.sources.iter().collect::<Vec<_>>();
        sources.sort_by_key(|source| source.id);
        for source in sources {
            output.push_str(&format!(
                "    {} => [{}, hex2bin({})],\n",
                source.id.0,
                emit_php_string_literal(&source.display_path),
                emit_php_string_literal(&hex_bytes(source.source.text.as_bytes())),
            ));
        }
    }
    output.push_str("];\n");
    output.push_str(&sites.borrow().emit_metadata(program)?);
    output.push_str(diagnostic_sites::RUNTIME);
    output.push_str("$__doria_catalogue = [\n");
    for entry in doria_diagnostic_catalogue::RUNTIME_CATALOGUE {
        output.push_str(&format!(
            "    {} => [{}, {}, {}, [{}]],\n",
            emit_php_string_literal(entry.code),
            emit_php_string_literal(entry.title),
            emit_php_string_literal(entry.primary_label),
            emit_php_string_literal(entry.explanation),
            entry
                .fact_names
                .iter()
                .map(|name| emit_php_string_literal(name))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    output.push_str("];\n\n");
    emit_checked_io_message_vocabulary(&mut output);
    output.push_str(
        r#"function __doria_source_location(int $location): array
{
    global $__doria_sources;
    $sourceId = intdiv($location, 4294967296);
    $offset = $location % 4294967296;
    [$path, $text] = $__doria_sources[$sourceId] ?? ["<unknown>", ""];
    return [$path, $text, $offset];
}

function __doria_source_line(int $location): int
{
    [, $text, $offset] = __doria_source_location($location);
    return substr_count(substr($text, 0, max(0, $offset)), "\n") + 1;
}

function __doria_panic(
    string $code,
    int $start,
    int $end,
    ?string $message = null,
    ?string $callable = null,
    array $facts = [],
    ?array $operation = null,
    ?array $frames = null,
)
{
    global $__doria_catalogue, $__doria_panicking, $__doria_frames, $__doria_frame_top;
    if ($start < 0) {
        // Code that runs at its caller's site panics there, in the
        // caller's frame.
        $running = __doria_error_site($__doria_frame_top === 0 ? 0 : $__doria_frames[$__doria_frame_top - 2]);
        [$start, $end, $callable] = [$running["start"], $running["end"], null];
    }
    if (!isset($__doria_catalogue[$code]) || !__doria_panic_facts_match($code, $facts)) {
        $code = "P1001";
        $facts = [];
        $message = null;
    }
    [$title, $label, $why] = $__doria_catalogue[$code];
    if ($code === "P1501") { $why = $facts["conflictReason"][1]; }
    [$sourcePath, $sourceText, $sourceStart] = __doria_source_location($start);
    [, , $sourceEnd] = __doria_source_location($end);
    $site = __doria_diagnostic_site($start, $end);
    $line = $site["line"];
    if (!$site["known"]) { $sourcePath = "<source unavailable>"; }
    // Primary labels and operation frames are separate compiler-owned spans.
    // Human rendering and private V2 transport consume this same snapshot.
    // A panic the native companion reports carries its own native frames.
    $frames ??= __doria_panic_frames($operation ?? $site);
    $function = $callable ?? "main";
    if ($callable === null && isset($frames[0])) {
        $function = $frames[0][0];
    }
    $channel = getenv("DORIA_RUNTIME_OUTCOME_V2");
    if (is_string($channel) && __doria_write_panic_outcome_v2(
        $channel, $code, $message, $site, $function, $facts, $frames,
    )) {
        $__doria_panicking = true;
        __doria_end_panic();
    }
    __doria_terminal_ending();
    @fwrite(__DORIA_STDERR, "Panic[" . $code . "]: " . $title . "\n\nWhere\n");
    @fwrite(__DORIA_STDERR, $sourcePath . " · line " . $line . " · " . $function . "\n");
    @fwrite(__DORIA_STDERR, __doria_source_excerpt($site, $label));
    @fwrite(__DORIA_STDERR, "\n\nWhy\n" . $why);
    if ($code === "P1000" && $message !== null) {
        @fwrite(__DORIA_STDERR, "\n\nNote\n" . $message);
    }
    @fwrite(__DORIA_STDERR, "\n\nCall Path");
    foreach ($frames as [$name, $framePath, $frameStart, $frameEnd, $frameLine]) {
        @fwrite(__DORIA_STDERR, "\n" . $name . " · " . $framePath . ":" . $frameLine);
    }
    @fwrite(__DORIA_STDERR, "\n\nProcess Exited With Status 101\n");
    $__doria_panicking = true;
    __doria_end_panic();
}

// PHP cannot unwind through the native companion library, so a panic during
// a region call ends the process through the shared runtime (Decision 0148
// section 23).
function __doria_end_panic(): never
{
    if (class_exists("__DoriaCompanion", false) && __DoriaCompanion::active()) {
        __DoriaCompanion::endProcess(101);
    }
    exit(101);
}

function __doria_read_line(string $prompt, int $start, int $end, string $callable): ?string
{
    if (__DORIA_NATIVE_STANDARD_IO) {
        return __DoriaNativeStandardIo::get()->intrinsic(0, $prompt, null, $start, $end, $callable);
    }
    if ($prompt !== "") {
        __doria_write_all(
            __DORIA_STDOUT,
            $prompt,
            $start,
            $end,
            __DoriaStdIoIoTarget::__doriaCaseStandardOutput(),
            __DoriaStdIoIoOperation::Write,
            $callable,
        );
    }
    __doria_flush_stdout($start, $end, $callable);
    error_clear_last();
    $line = @fgets(__DORIA_STDIN);
    if ($line === false) {
        if (feof(__DORIA_STDIN)) { return null; }
        __doria_throw_io(
            __DoriaStdIoIoOperation::Read,
            __DoriaStdIoIoTarget::__doriaCaseStandardInput(),
            error_get_last(),
            __doria_checked_origin($start, $end),
            $callable,
        );
    }
    if (str_ends_with($line, "\n")) {
        $line = substr($line, 0, -1);
        if (str_ends_with($line, "\r")) { $line = substr($line, 0, -1); }
    }
    $invalid = __doria_invalid_utf8($line);
    if ($invalid !== null) {
        [$valid, $length] = $invalid;
        __doria_throw(
            new __DoriaStdIoInvalidUtf8Error(
                __doria_invalid_utf8_message(
                    __DoriaStdIoUtf8InputSource::__doriaCaseStandardInput()
                ),
                __DoriaStdIoUtf8InputSource::__doriaCaseStandardInput(),
                $valid,
                $length,
            ),
            __doria_checked_origin($start, $end),
            $callable,
        );
    }
    return $line;
}

function __doria_read_file(string $path, int $start, int $end, string $callable): string
{
    if (str_contains($path, "\0")) {
        __doria_throw_io_validation(__DoriaStdIoIoOperation::Open, $path, __doria_checked_origin($start, $end), $callable);
    }
    error_clear_last();
    $file = @fopen($path, "rb");
    if ($file === false) {
        __doria_throw_io(
            __DoriaStdIoIoOperation::Open,
            __DoriaStdIoIoTarget::File($path),
            error_get_last(),
            __doria_checked_origin($start, $end),
            $callable,
        );
    }
    $contents = "";
    while (!feof($file)) {
        error_clear_last();
        $chunk = @fread($file, 8192);
        if ($chunk === false) {
            // The failed call's internal consumption is unknown. Preserve the
            // original error across close, without reporting a prefix as an
            // exact transferred-byte total.
            $hostError = error_get_last();
            @fclose($file);
            __doria_throw_io(
                __DoriaStdIoIoOperation::Read,
                __DoriaStdIoIoTarget::File($path),
                $hostError,
                __doria_checked_origin($start, $end),
                $callable,
            );
        }
        $contents .= $chunk;
    }
    error_clear_last();
    if (!@fclose($file)) {
        __doria_throw_io(
            __DoriaStdIoIoOperation::Read,
            __DoriaStdIoIoTarget::File($path),
            error_get_last(),
            __doria_checked_origin($start, $end),
            $callable,
            strlen($contents),
        );
    }
    $invalid = __doria_invalid_utf8($contents);
    if ($invalid !== null) {
        [$valid, $length] = $invalid;
        __doria_throw(
            new __DoriaStdIoInvalidUtf8Error(
                __doria_invalid_utf8_message(__DoriaStdIoUtf8InputSource::File($path)),
                __DoriaStdIoUtf8InputSource::File($path),
                $valid,
                $length,
            ),
            __doria_checked_origin($start, $end),
            $callable,
        );
    }
    return $contents;
}

function __doria_write_file(
    string $path,
    string $contents,
    int $start,
    int $end,
    string $callable,
): void
{
    __doria_write_file_mode($path, $contents, false, $start, $end, $callable);
}

function __doria_append_file(
    string $path,
    string $contents,
    int $start,
    int $end,
    string $callable,
): void
{
    __doria_write_file_mode($path, $contents, true, $start, $end, $callable);
}

function __doria_write_file_mode(
    string $path,
    string $contents,
    bool $append,
    int $start,
    int $end,
    string $callable,
): void {
    if (str_contains($path, "\0")) {
        __doria_throw_io_validation(__DoriaStdIoIoOperation::Open, $path, __doria_checked_origin($start, $end), $callable);
    }
    error_clear_last();
    $file = @fopen($path, $append ? "ab" : "wb");
    if ($file === false) {
        __doria_throw_io(
            __DoriaStdIoIoOperation::Open,
            __DoriaStdIoIoTarget::File($path),
            error_get_last(),
            __doria_checked_origin($start, $end),
            $callable,
        );
    }
    __doria_write_all(
        $file,
        $contents,
        $start,
        $end,
        __DoriaStdIoIoTarget::File($path),
        $append ? __DoriaStdIoIoOperation::Append : __DoriaStdIoIoOperation::Write,
        $callable,
    );
    error_clear_last();
    if (!@fclose($file)) {
        __doria_throw_io(
            $append ? __DoriaStdIoIoOperation::Append : __DoriaStdIoIoOperation::Write,
            __DoriaStdIoIoTarget::File($path),
            error_get_last(),
            __doria_checked_origin($start, $end),
            $callable,
            strlen($contents),
        );
    }
}

function __doria_is_broken_pipe(?array $error): bool
{
    if ($error === null || !isset($error["message"])) { return false; }
    $message = $error["message"];
    if (preg_match('/\berrno=32\b/', $message) === 1) { return true; }
    if (PHP_OS_FAMILY === "Windows" && preg_match('/\berrno=(?:109|232)\b/', $message) === 1) {
        return true;
    }
    return stripos($message, "broken pipe") !== false;
}

function __doria_system_code(?array $error): ?int
{
    if ($error === null || !isset($error["message"])) { return null; }
    if (preg_match('/\berrno=(\d+)\b/', $error["message"], $match) !== 1) { return null; }
    return (int) $match[1];
}

function __doria_io_reason(?array $error): __DoriaStdIoIoErrorReason
{
    $code = __doria_system_code($error);
    $reason = PHP_OS_FAMILY === "Windows" ? match ($code) {
            2, 3 => __DoriaStdIoIoErrorReason::NotFound,
            5, 32 => __DoriaStdIoIoErrorReason::PermissionDenied,
            1, 87, 123, 206 => __DoriaStdIoIoErrorReason::InvalidInput,
            995 => __DoriaStdIoIoErrorReason::Interrupted,
            4, 8, 14, 39, 112 => __DoriaStdIoIoErrorReason::ResourceExhausted,
            50 => __DoriaStdIoIoErrorReason::Unsupported,
            6, 109, 232 => __DoriaStdIoIoErrorReason::Closed,
            default => __DoriaStdIoIoErrorReason::Other,
        } : match ($code) {
        2 => __DoriaStdIoIoErrorReason::NotFound,
        1, 13 => __DoriaStdIoIoErrorReason::PermissionDenied,
        22, 36, 63 => __DoriaStdIoIoErrorReason::InvalidInput,
        4 => __DoriaStdIoIoErrorReason::Interrupted,
        12, 23, 24, 28 => __DoriaStdIoIoErrorReason::ResourceExhausted,
        38, 45, 78, 95 => __DoriaStdIoIoErrorReason::Unsupported,
        9, 32 => __DoriaStdIoIoErrorReason::Closed,
        default => __DoriaStdIoIoErrorReason::Other,
    };
    if ($reason !== __DoriaStdIoIoErrorReason::Other) { return $reason; }
    if ($error === null || !isset($error["message"])) { return $reason; }

    $message = strtolower($error["message"]);
    if (str_contains($message, "no such file or directory") ||
        str_contains($message, "cannot find the file") ||
        str_contains($message, "cannot find the path")) {
        return __DoriaStdIoIoErrorReason::NotFound;
    }
    if (str_contains($message, "permission denied") ||
        str_contains($message, "access is denied")) {
        return __DoriaStdIoIoErrorReason::PermissionDenied;
    }
    if (str_contains($message, "invalid argument") ||
        str_contains($message, "filename, directory name, or volume label syntax is incorrect")) {
        return __DoriaStdIoIoErrorReason::InvalidInput;
    }
    if (str_contains($message, "interrupted system call")) {
        return __DoriaStdIoIoErrorReason::Interrupted;
    }
    if (str_contains($message, "too many open files") ||
        str_contains($message, "no space left") ||
        str_contains($message, "not enough memory") ||
        str_contains($message, "insufficient system resources")) {
        return __DoriaStdIoIoErrorReason::ResourceExhausted;
    }
    if (str_contains($message, "operation not supported") ||
        str_contains($message, "not supported")) {
        return __DoriaStdIoIoErrorReason::Unsupported;
    }
    if (str_contains($message, "bad file descriptor") ||
        str_contains($message, "broken pipe") ||
        str_contains($message, "pipe has been ended") ||
        str_contains($message, "closed stream")) {
        return __DoriaStdIoIoErrorReason::Closed;
    }
    return $reason;
}

function __doria_io_operation_word(__DoriaStdIoIoOperation $operation): string
{
    global $__doria_io_message_vocabulary;
    return $__doria_io_message_vocabulary["operations"][$operation->name];
}

function __doria_io_reason_words(__DoriaStdIoIoErrorReason $reason): string
{
    global $__doria_io_message_vocabulary;
    return match ($reason) {
        __DoriaStdIoIoErrorReason::NotFound => $__doria_io_message_vocabulary["reasons"][0],
        __DoriaStdIoIoErrorReason::PermissionDenied => $__doria_io_message_vocabulary["reasons"][1],
        __DoriaStdIoIoErrorReason::InvalidInput => $__doria_io_message_vocabulary["reasons"][2],
        __DoriaStdIoIoErrorReason::Interrupted => $__doria_io_message_vocabulary["reasons"][3],
        __DoriaStdIoIoErrorReason::ResourceExhausted => $__doria_io_message_vocabulary["reasons"][4],
        __DoriaStdIoIoErrorReason::Unsupported => $__doria_io_message_vocabulary["reasons"][5],
        __DoriaStdIoIoErrorReason::Closed => $__doria_io_message_vocabulary["reasons"][6],
        __DoriaStdIoIoErrorReason::Other => $__doria_io_message_vocabulary["reasons"][7],
    };
}

function __doria_io_target_name(__DoriaStdIoIoTarget $target): string
{
    global $__doria_io_message_vocabulary;
    if ($target->__doriaMatchesCase(0)) {
        return $__doria_io_message_vocabulary["filePrefix"] .
            $target->__doriaPayloadAt(0) . $__doria_io_message_vocabulary["fileSuffix"];
    }
    if ($target->__doriaMatchesCase(1)) { return $__doria_io_message_vocabulary["stdin"]; }
    if ($target->__doriaMatchesCase(2)) { return $__doria_io_message_vocabulary["stdout"]; }
    if ($target->__doriaMatchesCase(3)) { return $__doria_io_message_vocabulary["stderr"]; }
    if ($target->__doriaMatchesCase(4)) { return $__doria_io_message_vocabulary["readinessSet"]; }
    if ($target->__doriaMatchesCase(5)) { return $__doria_io_message_vocabulary["transferPlan"]; }
    if ($target->__doriaMatchesCase(6)) { return $__doria_io_message_vocabulary["transferGroup"]; }
    $suffix = match (true) {
        $target->__doriaMatchesCase(8) => "processInputSuffix",
        $target->__doriaMatchesCase(9) => "processOutputSuffix",
        $target->__doriaMatchesCase(10) => "processErrorsSuffix",
        default => "processSuffix",
    };
    return $__doria_io_message_vocabulary["processPrefix"] . $target->__doriaPayloadAt(0) .
        $__doria_io_message_vocabulary[$suffix];
}

function __doria_invalid_utf8_message(__DoriaStdIoUtf8InputSource $source): string
{
    global $__doria_io_message_vocabulary;
    $target = $source->__doriaMatchesCase(0)
        ? $__doria_io_message_vocabulary["filePrefix"] . $source->__doriaPayloadAt(0) .
            $__doria_io_message_vocabulary["fileSuffix"]
        : $__doria_io_message_vocabulary["stdin"];
    return $__doria_io_message_vocabulary["invalidUtf8Prefix"] . $target;
}

function __doria_throw_io(
    __DoriaStdIoIoOperation $operation,
    __DoriaStdIoIoTarget $target,
    ?array $hostError,
    int $origin,
    string $callable,
    ?int $transferredByteCount = null,
    ?__DoriaStdIoIoErrorReason $reason = null,
): void {
    $systemCode = __doria_system_code($hostError);
    $reason ??= __doria_io_reason($hostError);
    __doria_throw_io_facts($operation, $target, $reason, $systemCode,
        $transferredByteCount, $origin, $callable);
}

function __doria_throw_io_facts(
    __DoriaStdIoIoOperation $operation, __DoriaStdIoIoTarget $target,
    __DoriaStdIoIoErrorReason $reason, ?int $systemCode, ?int $transferredByteCount,
    int $origin, string $callable,
): void {
    global $__doria_io_message_vocabulary;
    $message = $__doria_io_message_vocabulary["ioPrefix"] .
        __doria_io_operation_word($operation) . " " . __doria_io_target_name($target) .
        $__doria_io_message_vocabulary["separator"] . __doria_io_reason_words($reason);
    __doria_throw(new __DoriaStdIoIoError(
        $message,
        $operation,
        $target,
        $reason,
        $systemCode,
        $transferredByteCount,
    ), $origin, $callable);
}

function __doria_throw_io_validation(
    __DoriaStdIoIoOperation $operation,
    string $path,
    int $origin,
    string $callable,
): void {
    global $__doria_io_message_vocabulary;
    $target = __DoriaStdIoIoTarget::File($path);
    $reason = __DoriaStdIoIoErrorReason::InvalidInput;
    $message = $__doria_io_message_vocabulary["ioPrefix"] .
        __doria_io_operation_word($operation) . " " . __doria_io_target_name($target) .
        $__doria_io_message_vocabulary["separator"] . __doria_io_reason_words($reason);
    __doria_throw(new __DoriaStdIoIoError(
        $message,
        $operation,
        $target,
        $reason,
        null,
    ), $origin, $callable);
}

function __doria_invalid_utf8(string $value): ?array
{
    $length = strlen($value);
    for ($index = 0; $index < $length;) {
        $first = ord($value[$index]);
        if ($first <= 0x7f) { ++$index; continue; }
        if ($first >= 0xc2 && $first <= 0xdf) {
            $width = 2; $secondMin = 0x80; $secondMax = 0xbf;
        } elseif ($first === 0xe0) {
            $width = 3; $secondMin = 0xa0; $secondMax = 0xbf;
        } elseif (($first >= 0xe1 && $first <= 0xec) || ($first >= 0xee && $first <= 0xef)) {
            $width = 3; $secondMin = 0x80; $secondMax = 0xbf;
        } elseif ($first === 0xed) {
            $width = 3; $secondMin = 0x80; $secondMax = 0x9f;
        } elseif ($first === 0xf0) {
            $width = 4; $secondMin = 0x90; $secondMax = 0xbf;
        } elseif ($first >= 0xf1 && $first <= 0xf3) {
            $width = 4; $secondMin = 0x80; $secondMax = 0xbf;
        } elseif ($first === 0xf4) {
            $width = 4; $secondMin = 0x80; $secondMax = 0x8f;
        } else {
            return [$index, 1];
        }
        if ($index + $width > $length) { return [$index, null]; }
        $second = ord($value[$index + 1]);
        if ($second < $secondMin || $second > $secondMax) { return [$index, 1]; }
        for ($offset = 2; $offset < $width; ++$offset) {
            $continuation = ord($value[$index + $offset]);
            if ($continuation < 0x80 || $continuation > 0xbf) { return [$index, 1]; }
        }
        $index += $width;
    }
    return null;
}

function __doria_write_all(
    mixed $stream,
    string $value,
    int $start,
    int $end,
    __DoriaStdIoIoTarget $target,
    __DoriaStdIoIoOperation $operation,
    string $callable,
): void
{
    $offset = 0;
    $length = strlen($value);
    while ($offset < $length) {
        error_clear_last();
        $written = @fwrite($stream, substr($value, $offset));
        if ($written === false || $written === 0) {
            if (($target->__doriaMatchesCase(2) || $target->__doriaMatchesCase(3)) &&
                __doria_is_broken_pipe(error_get_last())) { exit(0); }
            // Zero establishes no progress in this call; FALSE does not.
            __doria_throw_io($operation, $target, error_get_last(), __doria_checked_origin($start, $end), $callable,
                $written === 0 ? $offset : null);
        }
        $offset += $written;
    }
}

function __doria_flush_stdout(int $start, int $end, string $callable): void
{
    error_clear_last();
    if (@fflush(__DORIA_STDOUT)) { return; }
    if (__doria_is_broken_pipe(error_get_last())) { exit(0); }
    __doria_throw_io(
        __DoriaStdIoIoOperation::Flush,
        __DoriaStdIoIoTarget::__doriaCaseStandardOutput(),
        error_get_last(),
        __doria_checked_origin($start, $end),
        $callable,
    );
}

function __doria_write_stdout(string $value, int $start, int $end, string $callable): void
{
    if (__DORIA_NATIVE_STANDARD_IO) {
        __DoriaNativeStandardIo::get()->intrinsic(6, null, $value, $start, $end, $callable);
        return;
    }
    __doria_write_all(
        __DORIA_STDOUT,
        $value,
        $start,
        $end,
        __DoriaStdIoIoTarget::__doriaCaseStandardOutput(),
        __DoriaStdIoIoOperation::Write,
        $callable,
    );
}

function __doria_write_stderr(string $value, int $start, int $end, string $callable): void
{
    if (__DORIA_NATIVE_STANDARD_IO) {
        __DoriaNativeStandardIo::get()->intrinsic(7, null, $value, $start, $end, $callable);
        return;
    }
    __doria_write_all(
        __DORIA_STDERR,
        $value,
        $start,
        $end,
        __DoriaStdIoIoTarget::__doriaCaseStandardError(),
        __DoriaStdIoIoOperation::Write,
        $callable,
    );
}

function __doria_sprintf(string $format, mixed ...$values): string
{
    return sprintf($format, ...$values);
}

function __doria_printf(
    int $start,
    int $end,
    string $callable,
    string $format,
    mixed ...$values,
): void
{
    $value = sprintf($format, ...$values);
    __doria_write_stdout($value, $start, $end, $callable);
}

"#,
    );
    output.push_str(&text.declarations);
    output.push_str(&text.entry);
    Ok(match (runtime, companion) {
        (Some(runtime), Some(sites)) => BackendOutput::TextWithCompanion {
            extension: "php".into(),
            contents: output,
            runtime: Box::new(runtime),
            companion: Box::new(crate::backend::CompanionBuild {
                program: sites.program().clone(),
                profile: crate::backend::NativeProfile::Fast,
                linking: linking.clone(),
            }),
        },
        (Some(runtime), None) => BackendOutput::TextWithRuntime {
            extension: "php".into(),
            contents: output,
            runtime: Box::new(runtime),
        },
        (None, _) => BackendOutput::Text {
            extension: "php".into(),
            contents: output,
        },
    })
}

fn emit_checked_io_message_vocabulary(output: &mut String) {
    use doria_diagnostic_catalogue::{
        IoMessageOperation, IoMessageReason, INVALID_UTF8_MESSAGE_PREFIX, IO_ERROR_MESSAGE_PREFIX,
        IO_ERROR_MESSAGE_SEPARATOR, IO_FILE_MESSAGE_PREFIX, IO_FILE_MESSAGE_SUFFIX,
        IO_PROCESS_ERRORS_SUFFIX, IO_PROCESS_INPUT_SUFFIX, IO_PROCESS_MESSAGE_PREFIX,
        IO_PROCESS_MESSAGE_SUFFIX, IO_PROCESS_OUTPUT_SUFFIX, IO_READINESS_SET_NAME,
        IO_STANDARD_ERROR_NAME, IO_STANDARD_INPUT_NAME, IO_STANDARD_OUTPUT_NAME,
        IO_TRANSFERRED_BYTE_COUNT_HEADING, IO_TRANSFER_GROUP_NAME, IO_TRANSFER_PLAN_NAME,
    };

    output.push_str("$__doria_io_message_vocabulary = [\n");
    for (key, value) in [
        ("ioPrefix", IO_ERROR_MESSAGE_PREFIX),
        ("separator", IO_ERROR_MESSAGE_SEPARATOR),
        ("filePrefix", IO_FILE_MESSAGE_PREFIX),
        ("fileSuffix", IO_FILE_MESSAGE_SUFFIX),
        ("stdin", IO_STANDARD_INPUT_NAME),
        ("stdout", IO_STANDARD_OUTPUT_NAME),
        ("stderr", IO_STANDARD_ERROR_NAME),
        ("readinessSet", IO_READINESS_SET_NAME),
        ("transferPlan", IO_TRANSFER_PLAN_NAME),
        ("transferGroup", IO_TRANSFER_GROUP_NAME),
        ("processPrefix", IO_PROCESS_MESSAGE_PREFIX),
        ("processSuffix", IO_PROCESS_MESSAGE_SUFFIX),
        ("processInputSuffix", IO_PROCESS_INPUT_SUFFIX),
        ("processOutputSuffix", IO_PROCESS_OUTPUT_SUFFIX),
        ("processErrorsSuffix", IO_PROCESS_ERRORS_SUFFIX),
        ("invalidUtf8Prefix", INVALID_UTF8_MESSAGE_PREFIX),
        ("progressHeading", IO_TRANSFERRED_BYTE_COUNT_HEADING),
    ] {
        output.push_str(&format!(
            "    {} => {},\n",
            emit_php_string_literal(key),
            emit_php_string_literal(value),
        ));
    }
    output.push_str("    \"operations\" => [");
    output.push_str(
        &IoMessageOperation::ALL
            .iter()
            .map(|operation| {
                format!(
                    "{} => {}",
                    emit_php_string_literal(operation.case_name()),
                    emit_php_string_literal(operation.word()),
                )
            })
            .collect::<Vec<_>>()
            .join(", "),
    );
    output.push_str("],\n    \"reasons\" => [");
    output.push_str(
        &IoMessageReason::ALL
            .iter()
            .map(|reason| emit_php_string_literal(reason.words()))
            .collect::<Vec<_>>()
            .join(", "),
    );
    output.push_str("],\n];\n\n");
}

fn emit_php_string_literal(value: &str) -> String {
    format!("\"{}\"", escape_php_string(value))
}

fn hex_bytes(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

fn php_source_location(span: Span, offset: usize) -> u64 {
    (u64::from(span.source.0) << 32)
        | (u64::try_from(offset).expect("source offsets fit in u64") & 0xffff_ffff)
}

/// Doria's checker owns visibility. Classes of one compiler-owned standard
/// source share internal members, which PHP `private` would forbid.
fn emit_member_access(access: &MemberAccess, source: crate::source::SourceId) -> &'static str {
    match access {
        MemberAccess::External => "public",
        MemberAccess::Internal if source.is_compiler_owned() => "public",
        MemberAccess::Internal => "private",
    }
}

fn php_top_level_constant_name(name: &str) -> String {
    format!("__DORIA_CONST_{}", php_constant_symbol(name))
}

fn php_type_symbol(name: &str) -> String {
    match name {
        "SortedDictionary" | "SortedSet" | "PriorityQueue" | "Deque" => name.to_string(),
        crate::compiler_known_io::IO_OPERATION => "__DoriaStdIoIoOperation".to_string(),
        crate::compiler_known_io::IO_TARGET => "__DoriaStdIoIoTarget".to_string(),
        crate::compiler_known_io::IO_ERROR_REASON => "__DoriaStdIoIoErrorReason".to_string(),
        crate::compiler_known_io::UTF8_INPUT_SOURCE => "__DoriaStdIoUtf8InputSource".to_string(),
        crate::compiler_known_io::IO_ERROR => "__DoriaStdIoIoError".to_string(),
        crate::compiler_known_io::INVALID_UTF8_ERROR => "__DoriaStdIoInvalidUtf8Error".to_string(),
        _ if name.contains('\\') => {
            format!("__DoriaQualified_{}", hex_bytes(name.as_bytes()))
        }
        // Keep Doria's case-sensitive type identity independent of PHP's
        // reserved words, built-in classes, and case-insensitive type names.
        _ => format!("__DoriaType_{}", hex_bytes(name.as_bytes())),
    }
}

fn php_constant_symbol(name: &str) -> String {
    if name.contains('\\') {
        format!("__DoriaQualified_{}", hex_bytes(name.as_bytes()))
    } else {
        name.to_string()
    }
}

fn php_function_name(name: &str) -> String {
    format!("__DoriaFunction_{}", hex_bytes(name.as_bytes()))
}

fn escape_php_string(value: &str) -> String {
    let mut output = String::new();
    for character in value.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '"' => output.push_str("\\\""),
            '$' => output.push_str("\\$"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            _ if character.is_ascii_control() => {
                // Keep generated PHP textual without changing the string's
                // bytes. Two hex digits cannot consume following payload digits.
                output.push_str(&format!("\\x{:02x}", character as u32));
            }
            _ => output.push(character),
        }
    }
    output
}

fn writeln(output: &mut String, indent: usize, line: &str) {
    write_indent(output, indent);
    output.push_str(line);
    output.push('\n');
}

fn write_indent(output: &mut String, indent: usize) {
    for _ in 0..indent {
        output.push_str("    ");
    }
}

#[cfg(test)]
mod string_literal_tests {
    use super::{emit_php_string_literal, php_execution};

    #[test]
    fn php_string_literals_roundtrip_controls_and_utf8_without_binary_source() {
        let mut value = (0_u8..=127).map(char::from).collect::<String>();
        value.push_str("\x000123abcdef\0\0Dória👩‍💻\\x00\\0\"$amount");
        let literal = emit_php_string_literal(&value);
        assert!(!literal
            .chars()
            .any(|character| character.is_ascii_control()));
        assert!(literal.contains("\\x000123abcdef"));
        let output = php_execution::Script::new(&format!("echo {literal};"))
            .command(&["-d", "ffi.enable=0"])
            .output()
            .expect("PHP is required for exact string-literal serialization parity");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(output.stdout, value.as_bytes());
    }
}
