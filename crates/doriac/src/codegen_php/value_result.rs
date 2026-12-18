//! The static result channel the PHP runtimes use to hand a byte region or a
//! stream outcome across a native boundary as plain fields.
//!
//! A producer writes the case tag and fields into `__DoriaValueResult` and the
//! caller rebuilds the value through the type's boxer before another call.

use super::{hex_bytes, writeln};
use crate::types::ByteRegionKind;

pub(super) const REGION_FIELDS: usize = 3;

const REGION_KINDS: [ByteRegionKind; 2] = [ByteRegionKind::Readonly, ByteRegionKind::Writable];

pub(super) fn region_result_type(kind: ByteRegionKind) -> i64 {
    match kind {
        ByteRegionKind::Readonly => -2,
        ByteRegionKind::Writable => -3,
    }
}

/// The function that records one enum case and its fields in the channel.
pub(super) fn writer_name(enum_name: &str, case: &str) -> String {
    format!(
        "__DoriaValueCase_{}_{}",
        hex_bytes(enum_name.as_bytes()),
        hex_bytes(case.as_bytes())
    )
}

/// The function that rebuilds a value of the named type from its fields.
pub(super) fn boxer_name(name: &str) -> String {
    format!("__DoriaValueBox_{}", hex_bytes(name.as_bytes()))
}

/// The class that holds a byte region of the named kind as fields.
pub(super) fn cell_name(name: &str) -> String {
    format!("__DoriaValueCell_{}", hex_bytes(name.as_bytes()))
}

/// Replaces the stream runtime's outcome tokens with the writer and boxer
/// functions the standard library's `ReadOutcome` and `WriteOutcome` declare.
pub(super) fn bind_native_results(mut runtime: String) -> String {
    for (token, enumeration, case) in [
        ("__DORIA_READ_DATA_RESULT__", "ReadOutcome", "Data"),
        ("__DORIA_READ_BLOCK_RESULT__", "ReadOutcome", "WouldBlock"),
        ("__DORIA_READ_EOF_RESULT__", "ReadOutcome", "EndOfStream"),
        ("__DORIA_READ_TIMEOUT_RESULT__", "ReadOutcome", "TimedOut"),
        ("__DORIA_WRITE_DATA_RESULT__", "WriteOutcome", "Accepted"),
        ("__DORIA_WRITE_BLOCK_RESULT__", "WriteOutcome", "WouldBlock"),
    ] {
        runtime = runtime.replace(
            token,
            &writer_name(&format!("Doria\\Std\\Io\\{enumeration}"), case),
        );
    }
    for (token, enumeration) in [
        ("__DORIA_READ_BOX__", "ReadOutcome"),
        ("__DORIA_WRITE_BOX__", "WriteOutcome"),
    ] {
        runtime = runtime.replace(
            token,
            &boxer_name(&format!("Doria\\Std\\Io\\{enumeration}")),
        );
    }
    runtime
}

pub(super) fn emit_runtime(output: &mut String) {
    writeln(output, 0, "final class __DoriaValueResult");
    writeln(output, 0, "{");
    writeln(output, 1, "public static int $type = -1;");
    writeln(output, 1, "public static int $tag = -1;");
    writeln(output, 1, "public static bool $present = false;");
    writeln(output, 1, "public static int $fields = 0;");
    for index in 0..REGION_FIELDS {
        writeln(
            output,
            1,
            &format!("public static mixed $field{index} = null;"),
        );
    }
    writeln(output, 1, "public static function clear(): void");
    writeln(output, 1, "{");
    writeln(output, 2, "self::$type = -1;");
    writeln(output, 2, "self::$tag = -1;");
    writeln(output, 2, "self::$present = false;");
    writeln(output, 2, "switch (self::$fields) {");
    for index in (0..REGION_FIELDS).rev() {
        writeln(
            output,
            3,
            &format!("case {}: self::$field{index} = null;", index + 1),
        );
    }
    writeln(output, 2, "}");
    writeln(output, 2, "self::$fields = 0;");
    writeln(output, 1, "}");
    writeln(output, 1, "public static function boxed(): mixed");
    writeln(output, 1, "{");
    writeln(output, 2, "if (!self::$present) { return null; }");
    writeln(output, 2, "return match (self::$type) {");
    for kind in REGION_KINDS {
        writeln(
            output,
            3,
            &format!(
                "{} => {}(self::$tag, self::$field0, self::$field1, self::$field2),",
                region_result_type(kind),
                boxer_name(kind.source_name()),
            ),
        );
    }
    writeln(
        output,
        3,
        "default => throw new LogicException('invalid Doria field result type'),",
    );
    writeln(output, 2, "};");
    writeln(output, 1, "}");
    writeln(output, 0, "}");
    output.push('\n');
}

/// The byte region boxers and the cells the hosted stream runtime keeps a
/// region in while a read or write is pending.
pub(super) fn emit_region_runtime(output: &mut String) {
    for kind in REGION_KINDS {
        let boxer = boxer_name(kind.source_name());
        writeln(
            output,
            0,
            &format!(
                "function {boxer}(int $tag, mixed $storage, mixed $offset, mixed $length): __DoriaByteRegion {{ return __DoriaByteRegion::__doriaFromFields($storage, $offset, $length, {}); }}",
                if kind.is_writable() { "true" } else { "false" },
            ),
        );
        output.push_str(
            &REGION_CELL
                .replace("__CELL__", &cell_name(kind.source_name()))
                .replace("__BOX__", &boxer)
                .replace("__TYPE__", &region_result_type(kind).to_string()),
        );
    }
}

const REGION_CELL: &str = r#"final class __CELL__ extends __DoriaCell
{
    public int $tag = -1;
    public bool $present = false;
    public mixed $field0 = null;
    public mixed $field1 = null;
    public mixed $field2 = null;
    public function __construct(int $tag = -1, bool $present = false, mixed $field0 = null, mixed $field1 = null, mixed $field2 = null)
    {
        $this->tag = $tag;
        $this->present = $present;
        $this->field0 = $field0;
        $this->field1 = $field1;
        $this->field2 = $field2;
    }
    public static function __doriaCopyFrom(__DoriaCell $source): self
    {
        $source->__doriaLoadFields();
        $copy = new self(__DoriaValueResult::$tag, __DoriaValueResult::$present, __DoriaValueResult::$field0, __DoriaValueResult::$field1, __DoriaValueResult::$field2);
        __DoriaValueResult::clear();
        return $copy;
    }
    public static function __doriaFromValue(mixed $value): self
    {
        $copy = new self();
        $copy->value = $value;
        return $copy;
    }
    public mixed $value {
        get => ($this->present ? __BOX__($this->tag, $this->field0, $this->field1, $this->field2) : null);
        set {
            $this->field0 = null;
            $this->field1 = null;
            $this->field2 = null;
            $this->present = false;
            $this->tag = -1;
            if ($value !== null) {
                $this->field0 = ($value)->__doriaRegionStorage();
                $this->field1 = ($value)->__doriaRegionOffset();
                $this->field2 = count($value);
                $this->present = true;
                $this->tag = 0;
            }
        }
    }
    public function __doriaProjectCell(): __DoriaCell { return $this; }
    public function __doriaIsPresent(): bool { return $this->present; }
    public function __doriaDropValue(): void
    {
        $this->field0 = null;
        $this->field1 = null;
        $this->field2 = null;
        $this->present = false;
        $this->tag = -1;
    }
    public function __doriaLoadFields(): void
    {
        __DoriaValueResult::clear();
        if ($this->present)
        {
            __DoriaValueResult::$field0 = $this->field0;
            __DoriaValueResult::$field1 = $this->field1;
            __DoriaValueResult::$field2 = $this->field2;
            __DoriaValueResult::$fields = 3;
            __DoriaValueResult::$tag = $this->tag;
            __DoriaValueResult::$type = __TYPE__;
            __DoriaValueResult::$present = true;
        }
    }
    public function __doriaStoreFields(): void
    {
        $this->field0 = __DoriaValueResult::$field0;
        $this->field1 = __DoriaValueResult::$field1;
        $this->field2 = __DoriaValueResult::$field2;
        $this->present = __DoriaValueResult::$present;
        $this->tag = __DoriaValueResult::$tag;
        __DoriaValueResult::clear();
        $this->live = true;
    }
}
"#;
