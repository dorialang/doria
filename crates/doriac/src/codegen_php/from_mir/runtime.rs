//! Classes whose storage the Doria runtime owns.
//!
//! A runtime-owned class keeps a handle on runtime storage in private
//! members. Its PHP constructor runs the runtime factory before the
//! constructor body, its accessors give the operations that read the
//! storage the handle, and dropping the object releases the storage once.

use super::{not_yet, Context, Emit};
use crate::mir::RuntimeClassPayload;

/// The members the class that keeps `payload` declares.
pub(super) fn emit_members(
    context: &Context<'_>,
    payload: RuntimeClassPayload,
    output: &mut String,
) -> Emit<()> {
    match payload {
        RuntimeClassPayload::CancellationSource => {
            let token = cancellation_token(context)?;
            let error = match context.program.classes.iter().find(|class| {
                class.declaration_name == crate::compiler_known_concurrency::CANCELLATION_ERROR
                    && class.source_span.source == crate::compiler_known_concurrency::SOURCE_ID
            }) {
                Some(class) => context.names.class_symbol(class.id)?,
                None => return super::malformed("a cancellation source without its error class"),
            };
            let message = super::super::emit_php_string_literal(
                crate::compiler_known_concurrency::CANCELLATION_NOTIFICATION_FAILURE_MESSAGE,
            );
            output.push_str(&format!(
                "    private ?{token} $__doriaCancellationToken = null;
    public function __doriaNewToken(): {token}
    {{
        return $this->__doriaCancellationToken->__doriaCopy();
    }}
    public function __doriaCancellationState(): FFI\\CData
    {{
        return $this->__doriaCancellationToken->__doriaCancellationState();
    }}
    public function __doriaCancellationRequested(): bool
    {{
        return __DoriaNativeIo::get()->dr_v1_cancellation_is_requested($this->__doriaCancellationState()) !== 0;
    }}
    public function __doriaCancel(): void
    {{
        $runtime = __DoriaNativeIo::get();
        $reason = $runtime->new('uint8_t[1]');
        $code = $runtime->new('int64_t[1]');
        $hasCode = $runtime->new('uint8_t[1]');
        $status = $runtime->dr_v1_cancellation_request($this->__doriaCancellationState(), $reason, $code, $hasCode);
        if ($status !== 0 && $status !== 1) {{ __DoriaNativeIo::fail('protocol'); }}
        if ($status === 1) {{ __doria_throw(new {error}({message}, $hasCode[0] === 0 ? null : $code[0]), 0, ''); }}
    }}
"
            ));
            Ok(())
        }
        _ => not_yet("runtime-owned classes"),
    }
}

/// The statements a constructor of the class that keeps `payload` runs
/// before its body: the runtime factory that allocates the storage.
pub(super) fn constructor_prologue(
    context: &Context<'_>,
    payload: RuntimeClassPayload,
) -> Emit<Vec<String>> {
    Ok(match payload {
        RuntimeClassPayload::CancellationSource => vec![
            "$state = __DoriaNativeIo::get()->dr_v1_cancellation_new();".into(),
            "if ($state === null || FFI::isNull($state)) { __doria_panic_at_current_site('P1601'); }"
                .into(),
            format!(
                "$this->__doriaCancellationToken = {}::__doriaFromState($state);",
                cancellation_token(context)?
            ),
        ],
        _ => Vec::new(),
    })
}

/// The statements that release the storage of an object of the class
/// that keeps `payload`, before its properties are dropped.
pub(super) fn drop_lines(payload: RuntimeClassPayload) -> Emit<Vec<String>> {
    Ok(match payload {
        RuntimeClassPayload::CancellationSource => vec![
            "$this->__doriaCancellationToken?->__doriaRelease();".into(),
            "$this->__doriaCancellationToken = null;".into(),
        ],
        _ => return not_yet("runtime-owned classes"),
    })
}

/// The PHP class of the cancellation token the program declares.
fn cancellation_token(context: &Context<'_>) -> Emit<String> {
    match context.program.classes.iter().find(|class| {
        matches!(
            class.inline_copy_type(),
            Some(crate::inline_value::InlineValueType::CancellationToken(_))
        )
    }) {
        Some(class) => context.names.class_symbol(class.id),
        None => super::malformed("a cancellation source without its token class"),
    }
}
