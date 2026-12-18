//! `Doria\Std\Term` intrinsic bodies for PHP output (Decision 0140).
//!
//! PHP output reaches the terminal through the same native runtime as every
//! other target, so one renderer, one event decoder and one restore ledger
//! serve the program whichever way it was built.

/// What every ending of a PHP program does about the terminal. The panic and
/// unhandled-error writers call it before they write, so the report lands on
/// the screen the user returns to, and PHP's own shutdown calls it for every
/// other exit. It does nothing until the program has used the terminal.
pub(super) const RUNTIME: &str = r#"
$__doria_terminal_runtime = null;

function __doria_terminal_runtime(): FFI
{
    global $__doria_terminal_runtime;
    if ($__doria_terminal_runtime === null) {
        $__doria_terminal_runtime = __DoriaNativeIo::get();
        register_shutdown_function('__doria_terminal_ending');
    }
    return $__doria_terminal_runtime;
}

function __doria_terminal_ending(): void
{
    global $__doria_terminal_runtime;
    if ($__doria_terminal_runtime !== null) {
        $__doria_terminal_runtime->dr_v1_terminal_process_ending();
    }
}
"#;
