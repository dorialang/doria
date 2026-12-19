//! The failure text of test assertions (`crate::assertions`), as PHP runtime
//! functions. MIR lowering writes each presentation and difference as a
//! compiler-private string operation; PHP output calls the function here
//! that computes the same text the interpreter and native output produce.

pub(in crate::codegen_php) const RUNTIME: &str = r#"
function __doria_bound_assertion_text(string $presentation): string
{
    if (strlen($presentation) <= 4096) { return $presentation; }
    $marker = "...<truncated>";
    $prefix = substr($presentation, 0, 4096 - strlen($marker));
    while ($prefix !== "" && preg_match('//u', $prefix) !== 1) { $prefix = substr($prefix, 0, -1); }
    return $prefix . $marker;
}

// One UTF-8 character as a quoted presentation writes it: quotes,
// backslashes and control characters (U+0000 to U+001F, U+007F to U+009F)
// escaped.
function __doria_assertion_escape(string $character): string
{
    $length = strlen($character);
    $code = $length === 1 ? ord($character)
        : ($length === 2 && ord($character[0]) === 0xc2 ? ord($character[1]) : 0xa0);
    return match ($character) {
        '"' => '\\"',
        '\\' => '\\\\',
        "\n" => '\\n',
        "\r" => '\\r',
        "\t" => '\\t',
        default => $code < 0x20 || ($code >= 0x7f && $code <= 0x9f)
            ? sprintf('\\u%04x', $code) : $character,
    };
}

function __doria_assertion_quote(string $value): string
{
    $limit = 4096;
    $marker = "...<truncated>";
    $contentLimit = $limit - 2 - strlen($marker);
    $result = '"';
    $truncated = false;
    preg_match_all('/./su', $value, $characters);
    foreach ($characters[0] as $character) {
        $escaped = __doria_assertion_escape($character);
        if (strlen($result) + strlen($escaped) + 1 > $limit
            || (strlen($result) - 1 + strlen($escaped) > $contentLimit && strlen($value) > $contentLimit)) {
            $truncated = true;
            break;
        }
        $result .= $escaped;
    }
    return $result . ($truncated ? $marker : '') . '"';
}

function __doria_assertion_difference(string $actual, string $expected, int $mode): string
{
    $actualGraphemes = __DoriaUnicode::split($actual, "");
    $expectedGraphemes = __DoriaUnicode::split($expected, "");
    $common = min(count($actualGraphemes), count($expectedGraphemes));
    $actualSkip = $mode === 2 ? count($actualGraphemes) - $common : 0;
    $expectedSkip = $mode === 2 ? count($expectedGraphemes) - $common : 0;
    $index = $common;
    for ($candidate = 0; $candidate < $common; ++$candidate) {
        if ($actualGraphemes[$actualSkip + $candidate] !== $expectedGraphemes[$expectedSkip + $candidate]) {
            $index = $candidate;
            break;
        }
    }
    $relation = $mode === 1 ? 'Prefix' : ($mode === 2 ? 'Suffix' : 'Value');
    return __doria_bound_assertion_text('First Differing Grapheme: ' . $index . "\n" .
        'Expected ' . $relation . ': ' . __doria_assertion_quote($expected) . "\n" .
        'Actual ' . $relation . ': ' . __doria_assertion_quote($actual) . "\n" .
        'Expected Grapheme Length: ' . count($expectedGraphemes) . "\n" .
        'Actual Grapheme Length: ' . count($actualGraphemes));
}

function __doria_assertion_bytes_difference(__DoriaBytes $actual, __DoriaBytes $expected): string
{
    $common = min(count($actual), count($expected));
    for ($index = 0; $index < $common; ++$index) {
        $actualByte = $actual->get($index, 0, 0, "");
        $expectedByte = $expected->get($index, 0, 0, "");
        if ($actualByte !== $expectedByte) {
            return "First Differing Byte: " . $index . "\nExpected Byte: " .
                sprintf('%02x', $expectedByte) . "\nActual Byte: " . sprintf('%02x', $actualByte);
        }
    }
    return "Expected Byte Length: " . count($expected) . "\nActual Byte Length: " .
        count($actual) . "\nDelta: " . (count($actual) - count($expected));
}

// The sum of two non-negative decimal numerals.
function __doria_assertion_decimal_add(string $left, string $right): string
{
    $carry = 0;
    $result = '';
    for ($leftIndex = strlen($left) - 1, $rightIndex = strlen($right) - 1;
        $leftIndex >= 0 || $rightIndex >= 0 || $carry !== 0; --$leftIndex, --$rightIndex) {
        $sum = $carry + ($leftIndex >= 0 ? ord($left[$leftIndex]) - 48 : 0) +
            ($rightIndex >= 0 ? ord($right[$rightIndex]) - 48 : 0);
        $result = chr(48 + ($sum % 10)) . $result;
        $carry = intdiv($sum, 10);
    }
    return $result;
}

// The delta is exact past the int64 range, as native output's 128-bit
// subtraction is.
function __doria_assertion_count_difference(int $actual, int $expected): string
{
    if ($actual >= 0 && $expected < 0) {
        $delta = __doria_assertion_decimal_add((string) $actual, substr((string) $expected, 1));
    } elseif ($actual < 0 && $expected > 0) {
        $delta = '-' . __doria_assertion_decimal_add(substr((string) $actual, 1), (string) $expected);
    } else {
        $delta = (string) ($actual - $expected);
    }
    return "Expected Count: " . $expected . "\nActual Count: " . $actual . "\nDelta: " . $delta;
}

function __doria_assertion_error_presentation(string $type, string $message): string
{
    $result = $type . ': ';
    preg_match_all('/./su', $message, $characters);
    foreach ($characters[0] as $character) { $result .= __doria_assertion_escape($character); }
    return __doria_bound_assertion_text($result);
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
    if ($type === 'string') { return __doria_assertion_quote($value); }
    if (is_bool($value)) { return $value ? 'true' : 'false'; }
    if (is_float($value)) { return __doria_float_text($value, $type === 'float32' ? 32 : 64); }
    if (is_int($value)) { return __doria_display($value); }
    // A unit enum case is a PHP enum case; a case Doria names `class` is
    // written with a prefix PHP accepts.
    if ($value instanceof \UnitEnum) {
        $name = $value->name;
        if (str_starts_with($name, '__doriaConstant_')) { $name = substr($name, 16); }
        return $type . '::' . $name;
    }
    return '<' . $type . '>';
}

// At most eight items, then a truncation marker. `$type` is the collection's
// Doria type as the source writes it. `$keyEnum` is the PHP enum of a
// dictionary whose PHP array is keyed by its cases' names.
function __doria_assertion_collection_presentation(mixed $value, string $type, ?string $keyEnum = null): string
{
    $count = is_array($value) || $value instanceof Countable ? count($value) : $value->count;
    if ($type === 'Bytes') {
        $items = [];
        foreach ($value as $byte) {
            if (count($items) === 8) { break; }
            $items[] = sprintf('%02x', $byte);
        }
        $suffix = $count > 8 ? ' ...<truncated>' : '';
        return __doria_bound_assertion_text(
            'Bytes(length: ' . $count . ', hex: "' . implode(' ', $items) . $suffix . '")');
    }
    if (str_starts_with($type, 'PriorityQueue<')) { return $type . '(count: ' . $count . ')'; }
    $dictionary = str_starts_with($type, 'Dictionary<') || str_starts_with($type, 'SortedDictionary<');
    $set = str_starts_with($type, 'Set<') || str_starts_with($type, 'SortedSet<');
    $typedArray = str_ends_with($type, '[]');
    $arguments = __doria_assertion_type_arguments($type);
    $keyType = $dictionary ? ($arguments[0] ?? 'mixed') : '';
    $valueType = $typedArray ? substr($type, 0, -2) : ($arguments[$dictionary ? 1 : 0] ?? 'mixed');
    $presentation = $typedArray ? '[' : $type . '(count: ' . $count . ') ' . (($dictionary || $set) ? '{' : '[');
    $shown = 0;
    foreach ($value as $key => $item) {
        if ($shown === 8) { break; }
        if ($shown !== 0) { $presentation .= ', '; }
        if ($keyEnum !== null) { $key = $keyEnum::{$key}; }
        if ($dictionary) { $presentation .= __doria_assertion_item_presentation($key, $keyType) . ' => '; }
        $presentation .= __doria_assertion_item_presentation($item, $valueType);
        ++$shown;
    }
    if ($count > 8) {
        if ($shown !== 0) { $presentation .= ', '; }
        $presentation .= '...<truncated>';
    }
    return __doria_bound_assertion_text($presentation . (($dictionary || $set) ? '}' : ']'));
}
"#;
