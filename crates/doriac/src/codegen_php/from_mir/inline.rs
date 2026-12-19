//! Compiler-known inline values written as PHP objects.
//!
//! An inline value (a `Duration`, a `Deadline`, a key, a Term value, a
//! standard stream view, a cancellation token) is an object of the final
//! class that declares it. The object keeps the value's one or two storage
//! words; a value is immutable, so a copy or a borrow shares the object.
//! A cancellation token instead keeps a claim on the runtime's shared
//! cancellation state: each owned copy is its own object holding its own
//! claim, and dropping the copy releases the claim once. A pointer or C
//! function pointer is a PHP `int` holding the address (Decision 0148,
//! amendment of 2026-12-18).

use super::body::Walk;
use super::{malformed, Context, Emit};
use crate::inline_value::{InlineValue, InlineValueKind, InlineValueType};
use crate::mir::{self, InlineValueExpression, InlineValueUseMode, NullableScalarExpression};

/// Whether dropping a value of `ty` releases something.
pub(super) fn has_cleanup(ty: InlineValueType) -> bool {
    ty.requires_owned_cleanup()
}

/// The PHP markers an inline value class implements.
pub(super) fn markers(ty: InlineValueType) -> &'static [&'static str] {
    if has_cleanup(ty) {
        &["__DoriaManagedCopy", "__DoriaValueEquatable"]
    } else {
        &["__DoriaValueEquatable"]
    }
}

/// The members of the class that declares the inline value `ty`.
pub(super) fn emit_members(
    context: &Context<'_>,
    ty: InlineValueType,
    output: &mut String,
) -> Emit<()> {
    let Some(kind) = InlineValueKind::for_name(ty.name()) else {
        return Ok(());
    };
    if kind == InlineValueKind::CancellationToken {
        output.push_str(
            r#"    private bool $__doriaReleased = false;
    private function __construct(private readonly FFI\CData $state)
    {
    }
    public static function __doriaFromState(FFI\CData $state): self
    {
        return new self($state);
    }
    public function __doriaCopy(): self
    {
        $retained = __DoriaNativeIo::get()->dr_v1_cancellation_retain($this->state);
        if ($retained === null || FFI::isNull($retained)) { __doria_panic_at_current_site('P1503'); }
        return new self($retained);
    }
    public function __doriaRelease(): void
    {
        if ($this->__doriaReleased) { return; }
        $this->__doriaReleased = true;
        __DoriaNativeIo::get()->dr_v1_cancellation_release($this->state);
    }
    public function __destruct()
    {
        if (__doria_cleanup_enabled()) { $this->__doriaRelease(); }
    }
    public function __doriaEquals(mixed $other): bool
    {
        // FFI pointer equality compares state addresses.
        return $other instanceof self && $other->state == $this->state;
    }
    public function __doriaCancellationState(): FFI\CData
    {
        return $this->state;
    }
"#,
        );
        return Ok(());
    }
    let wide = ty.storage_bytes() > 8;
    let mut members = String::from("    private readonly int $__doriaInlineBits;\n");
    if wide {
        members.push_str("    private readonly int $__doriaInlineHighBits;\n");
        members.push_str(
            "    private function __construct(int $__doriaInlineBits, int $__doriaInlineHighBits)
    {
        $this->__doriaInlineBits = $__doriaInlineBits;
        $this->__doriaInlineHighBits = $__doriaInlineHighBits;
    }
",
        );
    } else {
        members.push_str(
            "    private function __construct(int $__doriaInlineBits)
    {
        $this->__doriaInlineBits = $__doriaInlineBits;
    }
",
        );
    }
    let build = match kind {
        InlineValueKind::RegistrationKey => "self::__doriaFromRegistration($low, $high)",
        _ if wide => "new self($low, $high)",
        _ => "new self($low)",
    };
    let high = if wide {
        "$this->__doriaInlineHighBits"
    } else {
        "0"
    };
    let equal_high = if wide {
        " && $this->__doriaInlineHighBits === $other->__doriaInlineHighBits"
    } else {
        ""
    };
    members.push_str(&format!(
        "    public static function __doriaFromBits(int $low, int $high = 0): self
    {{
        return {build};
    }}
    public function __doriaLowWord(): int
    {{
        return $this->__doriaInlineBits;
    }}
    public function __doriaHighWord(): int
    {{
        return {high};
    }}
    public function __doriaEquals(mixed $other): bool
    {{
        return $other instanceof self && $this->__doriaInlineBits === $other->__doriaInlineBits{equal_high};
    }}
"
    ));
    output.push_str(&members);
    let mut extra = String::new();
    match kind {
        InlineValueKind::RegistrationKey => {
            super::super::streams::emit_registration_key_members(&mut extra, 1);
        }
        InlineValueKind::StandardInput
        | InlineValueKind::StandardOutput
        | InlineValueKind::StandardError => extra.push_str(
            "    public static function __doriaStandardView(): self
    {
        static $view = null;
        return $view ??= new self(0);
    }
",
        ),
        InlineValueKind::ReadTransferKey
        | InlineValueKind::WriteTransferKey
        | InlineValueKind::WatchKey => extra.push_str(
            "    public static function __doriaFromTransferKey(int $low, int $high): self
    {
        return new self($low, $high);
    }
    public function __doriaWriteNativeTransferKey(FFI\\CData $key): void
    {
        $key[0] = $this->__doriaInlineBits;
        $key[1] = $this->__doriaInlineHighBits;
    }
",
        ),
        InlineValueKind::Deadline => {
            if let Some(error) = context.program.classes.iter().find(|class| {
                class.declaration_name == crate::compiler_known_time::CLOCK_ERROR
                    && class.source_span.source == crate::compiler_known_time::SOURCE_ID
            }) {
                extra.push_str(&format!(
                    "    public static function __doriaFromNow(int $nanoseconds): self
    {{
        $runtime = __DoriaNativeIo::get();
        $low = $runtime->new('uint64_t[1]');
        $high = $runtime->new('int64_t[1]');
        $code = $runtime->new('int64_t[1]');
        $hasCode = $runtime->new('uint8_t[1]');
        $status = $runtime->dr_v1_deadline_from_now($nanoseconds, $low, $high, $code, $hasCode);
        if ($status !== 0 && $status !== 1) {{ __DoriaNativeIo::fail('protocol'); }}
        if ($status === 1) {{ __doria_throw(new {}({}, $hasCode[0] === 0 ? null : $code[0]), 0, ''); }}
        return new self($runtime->cast('int64_t[1]', $low)[0], $high[0]);
    }}
",
                    context.names.class_symbol(error.id)?,
                    super::super::emit_php_string_literal(
                        crate::compiler_known_time::CLOCK_FAILURE_MESSAGE
                    ),
                ));
            }
        }
        _ => {}
    }
    output.push_str(&extra);
    Ok(())
}

/// A PHP integer literal for the 64 bits of `word`.
fn word_literal(word: u64) -> String {
    let value = word as i64;
    if value == i64::MIN {
        "PHP_INT_MIN".into()
    } else {
        value.to_string()
    }
}

/// An inline value MIR spells as constant bits.
pub(super) fn constant(context: &Context<'_>, value: InlineValue) -> Emit<String> {
    // Runtime state has no constant bits: MIR validation admits no
    // fabricated cancellation token.
    if has_cleanup(value.ty) {
        return malformed("an inline value with runtime state is spelled as constant bits");
    }
    // A pointer is a PHP `int` holding the address (Decision 0148,
    // amendment of 2026-12-18).
    if value.ty == InlineValueType::Pointer {
        return Ok(word_literal(value.bits as u64));
    }
    let symbol = context.names.inline_symbol(value.ty)?;
    let low = word_literal(value.bits as u64);
    Ok(if value.ty.storage_bytes() > 8 {
        let high = word_literal((value.bits >> 64) as u64);
        format!("{symbol}::__doriaFromBits({low}, {high})")
    } else {
        format!("{symbol}::__doriaFromBits({low})")
    })
}

impl Walk<'_, '_> {
    pub(super) fn inline_value(&mut self, value: &InlineValueExpression) -> Emit<String> {
        match value {
            InlineValueExpression::FromWord {
                ty: InlineValueType::Pointer,
                word,
            } => self.integer(word),
            InlineValueExpression::FromWord { ty, word } => {
                let symbol = self.context.names.inline_symbol(*ty)?;
                let word = self.integer(word)?;
                Ok(format!("{symbol}::__doriaFromBits({word})"))
            }
            // An interface value of an inline value is its object.
            InlineValueExpression::InterfaceReceiver {
                receiver, transfer, ..
            } => self.operand_local(*receiver, *transfer),
            InlineValueExpression::CancellationToken { source, span, .. } => {
                let source = self.local(*source)?;
                let token = format!("{source}->__doriaNewToken()");
                Ok(match self.call_site(*span) {
                    Some(site) => format!("__doria_call_site({site}, {token})"),
                    None => token,
                })
            }
            InlineValueExpression::Use { ty, operand, mode } => {
                let transfer = *mode == InlineValueUseMode::TransferOwnedCopy;
                let text = match operand {
                    mir::Operand::Local(local) | mir::Operand::NullablePayload(local) => {
                        self.operand_local(*local, transfer)?
                    }
                    operand => self.operand(operand)?,
                };
                Ok(claim(*ty, *mode, text, false))
            }
            InlineValueExpression::Call {
                function,
                args,
                span,
                ..
            } => self.call(*function, args, *span),
            InlineValueExpression::Coalesce { left, right, .. } => {
                let left = self.nullable_scalar(left)?;
                let right = self.inline_value(right)?;
                Ok(format!("({left} ?? {right})"))
            }
        }
    }

    /// A nullable inline value read with the claim `mode` takes.
    pub(super) fn inline_claim(
        &mut self,
        ty: InlineValueType,
        value: &NullableScalarExpression,
        mode: InlineValueUseMode,
    ) -> Emit<String> {
        let transfer = mode == InlineValueUseMode::TransferOwnedCopy;
        let text = match value {
            NullableScalarExpression::Local { local, .. } => {
                self.operand_local(*local, transfer)?
            }
            value => self.nullable_scalar(value)?,
        };
        Ok(claim(ty, mode, text, true))
    }

    /// The word of a one-word inline value.
    pub(super) fn inline_word(&mut self, value: &InlineValueExpression) -> Emit<String> {
        let pointer = value.ty() == InlineValueType::Pointer;
        let value = self.inline_value(value)?;
        Ok(if pointer {
            value
        } else {
            format!("{value}->__doriaLowWord()")
        })
    }

    pub(super) fn drop_inline_value(
        &mut self,
        local: mir::LocalId,
        ty: InlineValueType,
    ) -> Emit<()> {
        if has_cleanup(ty) {
            let local = self.local(local)?;
            self.line(&format!("__doria_drop_value({local});"));
        }
        Ok(())
    }
}

/// `text` read with the claim `mode` takes: a copy of a value that holds
/// runtime state takes its own claim.
fn claim(ty: InlineValueType, mode: InlineValueUseMode, text: String, nullable: bool) -> String {
    if mode == InlineValueUseMode::Copy && has_cleanup(ty) {
        let access = if nullable { "?->" } else { "->" };
        format!("{text}{access}__doriaCopy()")
    } else {
        text
    }
}
