# 0072 Stage 14 floats and bool runtime

Status: Accepted

## Context

Stage 13 established typed fixed-width integer execution through MIR, the debug
interpreter, and Cranelift. The semantic type model already recognizes
`float32`, `float`/`float64`, and `bool`, but those values need one canonical
runtime and MIR model rather than backend-specific or condition-only paths.

## Canonical float types and representation

Doria has two canonical floating-point types:

```text
float32
float64
```

`float` is an exact source alias of `float64`; the two spellings identify one
semantic and runtime type. `float32` remains distinct. There is no implicit
conversion between the two widths or between integers and floats.

`float32` follows IEEE 754 binary32 and `float`/`float64` follows IEEE 754
binary64. Basic arithmetic rounds to nearest, ties to even. Every `float32`
operation rounds to binary32 and every `float64` operation rounds to binary64;
extended-precision intermediates must not become visible. Signed zero and
subnormal values are preserved. Overflow produces signed infinity. Gradual
underflow may produce a subnormal or signed zero.

Division by zero follows IEEE 754 and does not panic: nonzero divided by zero
produces signed infinity and zero divided by zero produces NaN. Float
arithmetic does not use integer-overflow panic rules. Fast-math,
reassociation, and NaN-eliding transformations are forbidden.

Supported float operators are unary `-`, binary `+`, `-`, `*`, `/`, all six
numeric comparisons, `++`, `--`, and `+=`, `-=`, `*=`, `/=`. Remainder,
shifts, bitwise operators, `%=`, and bitwise compound assignments are invalid
for floats.

NaN compares unequal to every value including itself. `!=` is true when either
operand is NaN, while `<`, `<=`, `>`, and `>=` are false. Positive and negative
zero compare equal. NaN payload bits and sign are not Doria-language semantics
in v1.0 and Stage 14 exposes no payload API. Non-NaN parity is bit-exact; NaN
parity is classification plus Doria-visible comparison behavior.

Float expressions and function arguments evaluate left-to-right. Backends may
not reorder visible operations.

## Float literals

Stage 14 retains the decimal syntax already accepted by the lexer and parser:
`0.0`, `1.0`, `42.5`, and `0.125`. It does not add exponent, leading-dot,
trailing-dot, suffix, NaN, or infinity syntax. Negative values remain unary
negation.

> **Amendment of 2026-12-17 (Exponent Float Literals):** float literals
> accept an exponent, such as `1e20` or `1.5e-3`. See the amendment at the end
> of this record.

An unconstrained floating literal defaults to canonical `float64`. In an
expected `float32` context it rounds directly to binary32; in an expected
`float`/`float64` context it rounds directly to binary64. Contextual literal
typing is not an implicit conversion. Integer literals never adopt float
context and float literals never adopt integer context. A nonzero literal that
rounds to infinity is a compile-time out-of-range diagnostic; subnormal and
zero-rounded literals remain valid.

## Runtime bool

`bool` is a real Copy scalar value type. `true` and `false` may be stored in
readonly or writable locals and passed to or returned from helper functions.
`main(): bool` remains invalid.

Supported bool operators are `!`/`not`, `&&`/`and`, `||`/`or`, `xor`, `==`,
and `!=`. The word and symbolic forms are exact synonyms. And/or short-circuit
in condition and value position; xor evaluates both operands. Bool equality
compares the two bool values. Ordered comparison, arithmetic, increment,
decrement, bitwise operators, and numeric conversions are invalid.

Conditions consume bool values directly. Integer, float, string, object, and
mixed truthiness remain invalid.

## Runtime and backend representation

MIR uses one scalar model for fixed-width integers, floats, and bools across
locals, operands, arguments, returns, assignments, and branch values. Strings
remain separate and compile-time-known in this stage.

The interpreter uses the compiler's bit-preserving float engine. Cranelift maps
`float32` to `F32`, `float64` to `F64`, and bool to canonical `I8` values 0 and
1. Bool value materialization uses the same short-circuit control flow as
branches. Cranelift enables no fast-math flags.

The PHP compatibility backend may implement exact bool and float64 subsets.
Float division uses `fdiv`, not PHP `/`. Float32 coverage and any conversion
whose exact Doria contract cannot be preserved must produce a clear backend
unsupported-feature diagnostic.

## Consequences

- Float and bool helper parameters, returns, calls, locals, and assignments are
  part of the durable interpreter/native parity contract.
- `main` remains limited to canonical `int`/`int64` or `void`.
- No implicit numeric conversion, truthiness, public bit API, float formatting,
  runtime string work, or LLVM backend is introduced.
- Decision 0042 defines the only Stage 14 cross-kind companion conversions.

## Affected components

- Numeric types and values, semantic literal typing, and diagnostics
- Typed MIR, lowering, deterministic dumps, and interpreter execution
- Cranelift scalar ABI, float operations, bool control flow, and conversions
- PHP compatibility diagnostics/lowering, LSP and editor status
- Examples, durable parity manifest/matrix, documentation, and CI

## Amendment, 2026-12-17: Exponent Float Literals

Andrew ruled on a card, "PHP-shaped exponents (Recommended)": accept `1e20`,
`1E20`, `1.5e-3` and `1.5e+3`. A float literal may end in an exponent: `e`
or `E`, an optional `+` or `-`, and one or more decimal digits. The digits
before the exponent are an integer part with an optional `.` and fraction
digits.

```doria
float $distance = 1.5e11;
float32 $epsilon = 1.1920929e-7;
float $count = 1e3;
```

- A literal with an exponent is always a float literal, as in PHP, so `1e3`
  is a `float` and never adopts integer context. Every finite nonzero value
  Doria prints, such as `1e20`, `1.5e-6` or `1.2345678901234568e20`, reads
  back as the same value.
- Contextual typing, rounding and the range rule above apply unchanged: in an
  expected `float32` context the literal rounds directly to binary32, a
  nonzero literal that rounds to infinity is a compile-time error (E0444),
  and a literal that rounds to a subnormal or zero is valid. `1e400` and, as
  a `float32`, `1e39` are rejected; `1e-400` is zero.
- An exponent without digits, such as `1e`, `1E+` or `1.5e-`, is a lexical
  error (L0001, "Exponent Has No Digits").
- `_` digit separators, in float literals and their exponents as elsewhere,
  stay with the planned numeric-literals slice. Leading-dot, trailing-dot,
  suffix, NaN and infinity literals are unchanged by this amendment.
- PHP output keeps each literal's exact value: a `float32` literal is emitted
  as its binary32 value, and a `float64` literal keeps its source text, which
  PHP reads as the same float.
