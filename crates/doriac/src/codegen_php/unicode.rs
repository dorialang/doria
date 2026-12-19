//! Doria's `String` operations for PHP output, over Unicode tables
//! generated from the data the native runtime reads (`doria_unicode::tables`).
//! PHP's own Unicode support (PCRE, mbstring, intl) follows other Unicode
//! versions or is optional, so the runtime reads none of it: grapheme
//! clusters, display width, trimming and case mapping are the native
//! runtime's, code point for code point (Decision 0148, amendment of
//! 2026-12-18: generated grapheme tables).

use std::fmt::Write as _;
use std::sync::OnceLock;

use super::emit_php_string_literal;

/// Emits the operations and the tables they read.
pub(super) fn emit_runtime(output: &mut String) {
    output.push_str(tables_text());
    output.push_str(RUNTIME);
}

/// The generated `__DoriaUnicodeTables` class: the same text for every
/// program, built once.
pub(super) fn tables_text() -> &'static str {
    static TEXT: OnceLock<String> = OnceLock::new();
    TEXT.get_or_init(|| render(&doria_unicode::tables::tables()))
}

fn render(tables: &doria_unicode::tables::Tables) -> String {
    let mut text = String::from(
        "\n// Generated from the Unicode data the native runtime reads\n// (doria_unicode::tables); do not edit.\nfinal class __DoriaUnicodeTables\n{\n",
    );
    let _ = writeln!(
        text,
        "    public const VERSION = {};",
        emit_php_string_literal(tables.unicode_version)
    );
    let valued = |text: &mut String, name: &str, ranges: &[(u32, u32, u8)]| {
        list(
            text,
            &format!("{name}_STARTS"),
            ranges.iter().map(|range| range.0),
        );
        list(
            text,
            &format!("{name}_ENDS"),
            ranges.iter().map(|range| range.1),
        );
        list(
            text,
            &format!("{name}_VALUES"),
            ranges.iter().map(|range| u32::from(range.2)),
        );
    };
    let ranges = |text: &mut String, name: &str, ranges: &[(u32, u32)]| {
        list(
            text,
            &format!("{name}_STARTS"),
            ranges.iter().map(|range| range.0),
        );
        list(
            text,
            &format!("{name}_ENDS"),
            ranges.iter().map(|range| range.1),
        );
    };
    valued(&mut text, "BREAK", &tables.grapheme_break);
    ranges(&mut text, "PICTOGRAPHIC", &tables.extended_pictographic);
    valued(&mut text, "CONJUNCT", &tables.conjunct_break);
    ranges(&mut text, "NOT_DRAWN", &tables.not_drawn);
    ranges(&mut text, "WIDE", &tables.wide);
    ranges(&mut text, "EMOJI", &tables.emoji);
    ranges(&mut text, "EMOJI_PRESENTATION", &tables.emoji_presentation);
    ranges(&mut text, "WHITE_SPACE", &tables.white_space);
    ranges(&mut text, "CASED", &tables.cased);
    ranges(&mut text, "CASE_IGNORABLE", &tables.case_ignorable);
    mapping(&mut text, "LOWER", &tables.lower);
    mapping(&mut text, "UPPER", &tables.upper);
    mapping(&mut text, "FOLD", &tables.fold);
    text.push_str("}\n");
    text
}

fn list(text: &mut String, name: &str, values: impl Iterator<Item = u32>) {
    let _ = write!(text, "    public const {name} = [");
    for (index, value) in values.enumerate() {
        if index != 0 {
            text.push(',');
        }
        let _ = write!(text, "{value}");
    }
    text.push_str("];\n");
}

fn mapping(text: &mut String, name: &str, mapping: &[(u32, String)]) {
    let _ = write!(text, "    public const {name} = [");
    for (index, (code_point, mapped)) in mapping.iter().enumerate() {
        if index != 0 {
            text.push(',');
        }
        let _ = write!(text, "{code_point}=>{}", emit_php_string_literal(mapped));
    }
    text.push_str("];\n");
}

const RUNTIME: &str = r#"
// Grapheme_Cluster_Break and Indic_Conjunct_Break values, as
// doria_unicode::tables numbers them.
const __DORIA_GCB_CONTROL = 1;
const __DORIA_GCB_CR = 2;
const __DORIA_GCB_EXTEND = 3;
const __DORIA_GCB_L = 4;
const __DORIA_GCB_LF = 5;
const __DORIA_GCB_LV = 6;
const __DORIA_GCB_LVT = 7;
const __DORIA_GCB_T = 8;
const __DORIA_GCB_V = 9;
const __DORIA_GCB_SPACING_MARK = 10;
const __DORIA_GCB_PREPEND = 11;
const __DORIA_GCB_REGIONAL_INDICATOR = 12;
const __DORIA_GCB_ZWJ = 13;
const __DORIA_INCB_CONSONANT = 1;
const __DORIA_INCB_EXTEND = 2;
const __DORIA_INCB_LINKER = 3;

final class __DoriaUnicode
{
    /** The position of the range holding `$codePoint`, or -1. */
    private static function find(array $starts, array $ends, int $codePoint): int
    {
        $low = 0;
        $high = count($starts) - 1;
        while ($low <= $high) {
            $middle = ($low + $high) >> 1;
            if ($codePoint < $starts[$middle]) {
                $high = $middle - 1;
            } elseif ($codePoint > $ends[$middle]) {
                $low = $middle + 1;
            } else {
                return $middle;
            }
        }
        return -1;
    }

    public static function breakOf(int $codePoint): int
    {
        $at = self::find(__DoriaUnicodeTables::BREAK_STARTS, __DoriaUnicodeTables::BREAK_ENDS, $codePoint);
        return $at < 0 ? 0 : __DoriaUnicodeTables::BREAK_VALUES[$at];
    }

    public static function conjunctOf(int $codePoint): int
    {
        $at = self::find(__DoriaUnicodeTables::CONJUNCT_STARTS, __DoriaUnicodeTables::CONJUNCT_ENDS, $codePoint);
        return $at < 0 ? 0 : __DoriaUnicodeTables::CONJUNCT_VALUES[$at];
    }

    public static function pictographic(int $codePoint): bool
    {
        return self::find(__DoriaUnicodeTables::PICTOGRAPHIC_STARTS, __DoriaUnicodeTables::PICTOGRAPHIC_ENDS, $codePoint) >= 0;
    }

    public static function whiteSpace(int $codePoint): bool
    {
        return self::find(__DoriaUnicodeTables::WHITE_SPACE_STARTS, __DoriaUnicodeTables::WHITE_SPACE_ENDS, $codePoint) >= 0;
    }

    private static function cased(int $codePoint): bool
    {
        return self::find(__DoriaUnicodeTables::CASED_STARTS, __DoriaUnicodeTables::CASED_ENDS, $codePoint) >= 0;
    }

    private static function caseIgnorable(int $codePoint): bool
    {
        return self::find(__DoriaUnicodeTables::CASE_IGNORABLE_STARTS, __DoriaUnicodeTables::CASE_IGNORABLE_ENDS, $codePoint) >= 0;
    }

    /** The code points of `$text` and the byte offset each starts at. */
    public static function decode(string $text): array
    {
        $points = [];
        $offsets = [];
        $length = strlen($text);
        for ($index = 0; $index < $length;) {
            $byte = ord($text[$index]);
            $offsets[] = $index;
            if ($byte < 0x80) {
                $points[] = $byte;
                $index += 1;
            } elseif ($byte < 0xE0) {
                $points[] = (($byte & 0x1F) << 6) | (ord($text[$index + 1]) & 0x3F);
                $index += 2;
            } elseif ($byte < 0xF0) {
                $points[] = (($byte & 0x0F) << 12) | ((ord($text[$index + 1]) & 0x3F) << 6)
                    | (ord($text[$index + 2]) & 0x3F);
                $index += 3;
            } else {
                $points[] = (($byte & 0x07) << 18) | ((ord($text[$index + 1]) & 0x3F) << 12)
                    | ((ord($text[$index + 2]) & 0x3F) << 6) | (ord($text[$index + 3]) & 0x3F);
                $index += 4;
            }
        }
        return [$points, $offsets];
    }

    /**
     * The byte offsets of `$text`'s extended grapheme cluster boundaries
     * (UAX #29), from 0 to the text's length.
     */
    public static function boundaries(string $text): array
    {
        $length = strlen($text);
        if ($length === 0) { return [0]; }
        if (preg_match('/[^\x00-\x7F]/', $text) !== 1) {
            // ASCII: every character is a cluster but CR LF.
            $boundaries = [0];
            for ($index = 1; $index < $length; ++$index) {
                if ($text[$index - 1] !== "\r" || $text[$index] !== "\n") { $boundaries[] = $index; }
            }
            $boundaries[] = $length;
            return $boundaries;
        }
        [$points, $offsets] = self::decode($text);
        $boundaries = [0];
        $previous = self::breakOf($points[0]);
        // Regional indicators in a row ending at the previous character.
        $indicators = $previous === __DORIA_GCB_REGIONAL_INDICATOR ? 1 : 0;
        // GB11: Extended_Pictographic Extend* so far, and whether a ZWJ
        // followed one.
        $pictographic = self::pictographic($points[0]);
        $joined = false;
        // GB9c: 1 after a consonant, 2 once a linker follows it.
        $conjunct = self::conjunctOf($points[0]) === __DORIA_INCB_CONSONANT ? 1 : 0;
        $count = count($points);
        for ($position = 1; $position < $count; ++$position) {
            $point = $points[$position];
            $current = self::breakOf($point);
            $incb = self::conjunctOf($point);
            if ($previous === __DORIA_GCB_CR && $current === __DORIA_GCB_LF) {
                $breaks = false;
            } elseif ($previous === __DORIA_GCB_CONTROL || $previous === __DORIA_GCB_CR || $previous === __DORIA_GCB_LF) {
                $breaks = true;
            } elseif ($current === __DORIA_GCB_CONTROL || $current === __DORIA_GCB_CR || $current === __DORIA_GCB_LF) {
                $breaks = true;
            } elseif ($previous === __DORIA_GCB_L && ($current === __DORIA_GCB_L || $current === __DORIA_GCB_V
                || $current === __DORIA_GCB_LV || $current === __DORIA_GCB_LVT)) {
                $breaks = false;
            } elseif (($previous === __DORIA_GCB_LV || $previous === __DORIA_GCB_V)
                && ($current === __DORIA_GCB_V || $current === __DORIA_GCB_T)) {
                $breaks = false;
            } elseif (($previous === __DORIA_GCB_LVT || $previous === __DORIA_GCB_T) && $current === __DORIA_GCB_T) {
                $breaks = false;
            } elseif ($current === __DORIA_GCB_EXTEND || $current === __DORIA_GCB_ZWJ
                || $current === __DORIA_GCB_SPACING_MARK || $previous === __DORIA_GCB_PREPEND) {
                $breaks = false;
            } elseif ($conjunct === 2 && $incb === __DORIA_INCB_CONSONANT) {
                $breaks = false;
            } elseif ($joined && self::pictographic($point)) {
                $breaks = false;
            } elseif ($previous === __DORIA_GCB_REGIONAL_INDICATOR && $current === __DORIA_GCB_REGIONAL_INDICATOR
                && $indicators % 2 === 1) {
                $breaks = false;
            } else {
                $breaks = true;
            }
            if ($breaks) { $boundaries[] = $offsets[$position]; }
            $indicators = $current === __DORIA_GCB_REGIONAL_INDICATOR ? $indicators + 1 : 0;
            $joined = $current === __DORIA_GCB_ZWJ && $pictographic;
            if (self::pictographic($point)) {
                $pictographic = true;
            } elseif ($current !== __DORIA_GCB_EXTEND) {
                $pictographic = false;
            }
            if ($incb === __DORIA_INCB_CONSONANT) {
                $conjunct = 1;
            } elseif ($conjunct !== 0 && $incb === __DORIA_INCB_LINKER) {
                $conjunct = 2;
            } elseif ($incb !== __DORIA_INCB_EXTEND) {
                $conjunct = 0;
            }
            $previous = $current;
        }
        $boundaries[] = $length;
        return $boundaries;
    }

    public static function count(string $text): int
    {
        return count(self::boundaries($text)) - 1;
    }

    /** The end of the cluster that starts at byte `$offset`; the length from the end. */
    public static function boundaryAfter(string $text, int $offset): int
    {
        $length = strlen($text);
        if ($offset < 0 || $offset >= $length || (ord($text[$offset]) & 0xC0) === 0x80) { return $length; }
        $rest = self::boundaries(substr($text, $offset));
        return isset($rest[1]) ? $offset + $rest[1] : $length;
    }

    /** The text between two byte offsets, or "" when they are not character boundaries in it. */
    public static function between(string $text, int $start, int $end): string
    {
        $length = strlen($text);
        $boundary = static fn (int $offset): bool =>
            $offset === $length || (ord($text[$offset]) & 0xC0) !== 0x80;
        if ($start < 0 || $end < $start || $end > $length || !$boundary($start) || !$boundary($end)) { return ""; }
        return substr($text, $start, $end - $start);
    }

    public static function displayWidth(string $text): int
    {
        if (preg_match('/[^\x00-\x7F]/', $text) !== 1) {
            return strlen($text) - preg_match_all('/[\x00-\x1F\x7F]/', $text);
        }
        $boundaries = self::boundaries($text);
        $width = 0;
        for ($index = 1; $index < count($boundaries); ++$index) {
            $width += self::clusterWidth(substr($text, $boundaries[$index - 1], $boundaries[$index] - $boundaries[$index - 1]));
        }
        return $width;
    }

    private static function clusterWidth(string $cluster): int
    {
        [$points] = self::decode($cluster);
        foreach ($points as $point) {
            if (self::find(__DoriaUnicodeTables::NOT_DRAWN_STARTS, __DoriaUnicodeTables::NOT_DRAWN_ENDS, $point) >= 0) { continue; }
            $wide = self::find(__DoriaUnicodeTables::WIDE_STARTS, __DoriaUnicodeTables::WIDE_ENDS, $point) >= 0;
            $emoji = self::find(__DoriaUnicodeTables::EMOJI_PRESENTATION_STARTS, __DoriaUnicodeTables::EMOJI_PRESENTATION_ENDS, $point) >= 0
                || (self::find(__DoriaUnicodeTables::EMOJI_STARTS, __DoriaUnicodeTables::EMOJI_ENDS, $point) >= 0
                    && str_contains($cluster, "\u{FE0F}"));
            return $wide || $emoji ? 2 : 1;
        }
        return 0;
    }

    /** `[start, end]` of `$text` without the white space `$mode` trims: 0 both, 1 start, 2 end. */
    public static function trim(string $text, int $mode): string
    {
        [$points, $offsets] = self::decode($text);
        $length = strlen($text);
        $start = 0;
        if ($mode !== 2) {
            $start = $length;
            foreach ($points as $position => $point) {
                if (!self::whiteSpace($point)) { $start = $offsets[$position]; break; }
            }
        }
        $end = $length;
        if ($mode !== 1) {
            $end = 0;
            for ($position = count($points) - 1; $position >= 0; --$position) {
                if (!self::whiteSpace($points[$position])) {
                    $end = $position + 1 < count($points) ? $offsets[$position + 1] : $length;
                    break;
                }
            }
        }
        $start = min($start, $end);
        return substr($text, $start, $end - $start);
    }

    /**
     * Every occurrence of `$needle` in `$text` that starts and ends on a
     * cluster boundary, as `[clusterIndex, start, end]`, overlapping ones
     * included.
     */
    public static function matches(string $text, string $needle): array
    {
        $boundaries = self::boundaries($text);
        $ends = array_flip($boundaries);
        $length = strlen($needle);
        $matches = [];
        foreach ($boundaries as $index => $start) {
            $end = $start + $length;
            if ($end > strlen($text) || substr_compare($text, $needle, $start, $length) !== 0 && $length !== 0) { continue; }
            if (isset($ends[$end])) { $matches[] = [$index, $start, $end]; }
        }
        return $matches;
    }

    private static function boundaryAt(string $text, int $offset): bool
    {
        return in_array($offset, self::boundaries($text), true);
    }

    public static function contains(string $text, string $needle): bool
    {
        if ($needle === "") { return true; }
        if (!str_contains($text, $needle)) { return false; }
        return self::matches($text, $needle) !== [];
    }

    public static function startsWith(string $text, string $prefix): bool
    {
        if ($prefix === "") { return true; }
        return str_starts_with($text, $prefix) && self::boundaryAt($text, strlen($prefix));
    }

    public static function endsWith(string $text, string $suffix): bool
    {
        if ($suffix === "") { return true; }
        return str_ends_with($text, $suffix) && self::boundaryAt($text, strlen($text) - strlen($suffix));
    }

    public static function indexOf(string $text, string $needle, bool $last): ?int
    {
        $matches = self::matches($text, $needle);
        if ($matches === []) { return null; }
        return ($last ? $matches[count($matches) - 1] : $matches[0])[0];
    }

    /** The occurrences that do not overlap one before them. */
    private static function separate(array $matches): array
    {
        $kept = [];
        $cursor = 0;
        foreach ($matches as $match) {
            if ($match[1] < $cursor) { continue; }
            $kept[] = $match;
            $cursor = $match[2];
        }
        return $kept;
    }

    public static function countOccurrences(string $text, string $needle): int
    {
        if ($needle === "") { return self::count($text) + 1; }
        return count(self::separate(self::matches($text, $needle)));
    }

    public static function replace(string $text, string $search, string $replacement): string
    {
        $output = "";
        $cursor = 0;
        foreach (self::separate(self::matches($text, $search)) as [, $start, $end]) {
            $output .= substr($text, $cursor, $start - $cursor) . $replacement;
            $cursor = $end;
        }
        return $output . substr($text, $cursor);
    }

    public static function split(string $text, string $separator): array
    {
        $fields = [];
        if ($separator === "") {
            $boundaries = self::boundaries($text);
            for ($index = 1; $index < count($boundaries); ++$index) {
                if ($boundaries[$index] !== $boundaries[$index - 1]) {
                    $fields[] = substr($text, $boundaries[$index - 1], $boundaries[$index] - $boundaries[$index - 1]);
                }
            }
            return $fields;
        }
        $cursor = 0;
        foreach (self::separate(self::matches($text, $separator)) as [, $start, $end]) {
            $fields[] = substr($text, $cursor, $start - $cursor);
            $cursor = $end;
        }
        $fields[] = substr($text, $cursor);
        return $fields;
    }

    /** The clusters `$start` and `$length` select; `$length` is not negative. */
    public static function slice(string $text, int $start, ?int $length): string
    {
        $boundaries = self::boundaries($text);
        $count = count($boundaries) - 1;
        $first = $start < 0 ? max($count + $start, 0) : min($start, $count);
        $wanted = $length ?? $count - $first;
        $last = $wanted > $count - $first ? $count : $first + $wanted;
        return substr($text, $boundaries[$first], $boundaries[$last] - $boundaries[$first]);
    }

    /** `$text` mapped to lowercase (0), uppercase (1) or case folded (2). */
    public static function mapCase(string $text, int $mapping): string
    {
        $table = match ($mapping) {
            0 => __DoriaUnicodeTables::LOWER,
            1 => __DoriaUnicodeTables::UPPER,
            default => __DoriaUnicodeTables::FOLD,
        };
        [$points, $offsets] = self::decode($text);
        $output = "";
        $count = count($points);
        for ($position = 0; $position < $count; ++$position) {
            $point = $points[$position];
            if ($mapping === 0 && $point === 0x03A3 && self::finalSigma($points, $position)) {
                $output .= "\u{03C2}";
                continue;
            }
            $output .= $table[$point] ?? substr($text, $offsets[$position],
                ($position + 1 < $count ? $offsets[$position + 1] : strlen($text)) - $offsets[$position]);
        }
        return $output;
    }

    /**
     * Final_Sigma: a cased letter before, and none after, past
     * case-ignorable characters; a cased character counts as cased first.
     */
    private static function finalSigma(array $points, int $position): bool
    {
        $before = false;
        for ($index = $position - 1; $index >= 0; --$index) {
            if (self::cased($points[$index])) { $before = true; break; }
            if (!self::caseIgnorable($points[$index])) { break; }
        }
        if (!$before) { return false; }
        for ($index = $position + 1; $index < count($points); ++$index) {
            if (self::cased($points[$index])) { return false; }
            if (!self::caseIgnorable($points[$index])) { return true; }
        }
        return true;
    }

    /** `$text` with only its first cluster case mapped. */
    public static function mapFirstCase(string $text, int $mapping): string
    {
        $boundaries = self::boundaries($text);
        $end = $boundaries[1] ?? 0;
        return self::mapCase(substr($text, 0, $end), $mapping) . substr($text, $end);
    }

    /**
     * The occurrences of `$needle` in `$text` compared case folded, each
     * folded cluster by cluster, as `[clusterIndex, start, end]`.
     */
    public static function foldedMatches(string $text, string $needle): array
    {
        $boundaries = self::boundaries($text);
        $folded = "";
        $offsets = [0 => 0];
        for ($index = 1; $index < count($boundaries); ++$index) {
            $folded .= self::mapCase(substr($text, $boundaries[$index - 1], $boundaries[$index] - $boundaries[$index - 1]), 2);
            $offsets[$index] = strlen($folded);
        }
        $positions = array_flip($offsets);
        $needle = self::mapCase($needle, 2);
        $length = strlen($needle);
        $matches = [];
        foreach ($offsets as $index => $start) {
            $end = $start + $length;
            if (!isset($positions[$end])) { continue; }
            if ($length === 0 || substr_compare($folded, $needle, $start, $length) === 0) {
                $matches[] = [$index, $boundaries[$index], $boundaries[$positions[$end]]];
            }
        }
        return $matches;
    }

    public static function indexOfIgnoringCase(string $text, string $needle, bool $last): ?int
    {
        $matches = self::foldedMatches($text, $needle);
        if ($matches === []) { return null; }
        return ($last ? $matches[count($matches) - 1] : $matches[0])[0];
    }

    public static function startsWithIgnoringCase(string $text, string $prefix): bool
    {
        return (self::foldedMatches($text, $prefix)[0][1] ?? -1) === 0;
    }

    public static function endsWithIgnoringCase(string $text, string $suffix): bool
    {
        foreach (self::foldedMatches($text, $suffix) as [, , $end]) {
            if ($end === strlen($text)) { return true; }
        }
        return false;
    }

    public static function equalsIgnoringCase(string $left, string $right): bool
    {
        return self::mapCase($left, 2) === self::mapCase($right, 2);
    }

    /** The byte length of the first `$count` clusters of `$text`. */
    public static function prefixLength(string $text, int $count): int
    {
        $boundaries = self::boundaries($text);
        return $boundaries[$count] ?? strlen($text);
    }
}

function __doria_string_slice(string $text, int $start, ?int $length,
    int $operationStart, int $operationEnd, int $lengthStart, int $lengthEnd, string $callable): string
{
    if ($length !== null && $length < 0) {
        __doria_panic("P1201", $lengthStart, $lengthEnd, null, $callable, ["length" => [1, $length]],
            __doria_diagnostic_site($operationStart, $operationEnd));
    }
    return __DoriaUnicode::slice($text, $start, $length);
}

function __doria_string_repeat(string $text, int $count,
    int $operationStart, int $operationEnd, int $countStart, int $countEnd, string $callable): string
{
    if ($count < 0) {
        __doria_panic("P1204", $countStart, $countEnd, null, $callable, ["count" => [1, $count]],
            __doria_diagnostic_site($operationStart, $operationEnd));
    }
    if ($count !== 0 && strlen($text) > intdiv(PHP_INT_MAX, $count)) {
        __doria_panic("P1205", $operationStart, $operationEnd, null, $callable, [],
            __doria_diagnostic_site($operationStart, $operationEnd));
    }
    return str_repeat($text, $count);
}

function __doria_string_pad(string $text, int $length, string $padding, bool $start,
    int $operationStart, int $operationEnd, int $lengthStart, int $lengthEnd,
    int $paddingStart, int $paddingEnd, string $callable): string
{
    $site = __doria_diagnostic_site($operationStart, $operationEnd);
    if ($length < 0) {
        __doria_panic("P1202", $lengthStart, $lengthEnd, null, $callable, ["requestedLength" => [1, $length]], $site);
    }
    $current = __DoriaUnicode::count($text);
    if ($length <= $current) { return $text; }
    $paddingCount = __DoriaUnicode::count($padding);
    if ($paddingCount === 0) {
        __doria_panic("P1203", $paddingStart, $paddingEnd, null, $callable, [
            "operation" => [4, $start ? "padStart" : "padEnd"],
            "value" => [4, $text],
            "currentGraphemeLength" => [2, $current],
            "requestedGraphemeLength" => [1, $length],
            "paddingGraphemeLength" => [2, $paddingCount],
        ], $site);
    }
    $required = $length - $current;
    $fill = str_repeat($padding, intdiv($required, $paddingCount))
        . substr($padding, 0, __DoriaUnicode::prefixLength($padding, $required % $paddingCount));
    return $start ? $fill . $text : $text . $fill;
}
"#;
