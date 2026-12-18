//! Numeric updates retain one checked storage home through evaluation and commit.

pub(super) const RUNTIME: &str = r#"
function __doria_numeric_assign(int|float &$place, int|float $value): void
{
    $place = $value;
}

function __doria_numeric_assign_cell(__DoriaCell $place, int|float $value): void
{
    $place->value = $value;
}

function __doria_float_operation(string $op, float $left, float $right): float
{
    return match ($op) {
        "+" => $left + $right,
        "-" => $left - $right,
        "*" => $left * $right,
        "/" => fdiv($left, $right),
        default => throw new LogicException("compiler float operation is unknown"),
    };
}

// A Doria `float32` is carried in a PHP float that always holds a binary32
// value. Rounding a binary64 number to binary32 is one IEEE conversion.
function __doria_float32(float $value): float
{
    return unpack('G', pack('G', $value))[1];
}

// One binary64 operation on two binary32 values, rounded once to binary32, is
// the binary32 operation: binary64 carries 53 bits, at least 2 * 24 + 2.
function __doria_float32_operation(string $op, float $left, float $right): float
{
    return __doria_float32(__doria_float_operation($op, $left, $right));
}

// `Float::toInt(value)` truncates toward zero. NaN, an infinity and a value
// outside the canonical `int` have no result; the panic points at the value,
// inside the conversion.
function __doria_float_to_int(float $value, int $start, int $end,
    int $valueStart, int $valueEnd, string $callable): int
{
    if (!($value >= -9223372036854775808.0 && $value < 9223372036854775808.0)) {
        __doria_panic("P1110", $valueStart, $valueEnd, null, $callable,
            [], __doria_diagnostic_site($start, $end));
    }
    return (int) $value;
}
"#;
