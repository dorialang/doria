//! Unsafe code and the foreign function interface (Decision 0148): the
//! checks that run once lowering knows the facts they read.

use crate::collections::HashSet;

use crate::diagnostics::Diagnostic;

/// Section 16's `WindowsLastError` capture exists only on Windows, so a
/// call that emitted code makes to a binding capturing it on another target
/// is a compile error. A call in a branch whose condition is constant false
/// for the target is not emitted (section 17), so a binding used only under
/// `Platform::operatingSystem == OperatingSystem::Windows` builds everywhere.
pub const WINDOWS_LAST_ERROR_CODE: &str = "E0817";

/// One E0817 diagnostic per emitted call to a binding capturing
/// `WindowsLastError` when `target` is not Windows, in program order.
pub fn windows_last_error_off_windows(
    program: &crate::mir::Program,
    target: crate::c_layout::CTarget,
) -> Vec<Diagnostic> {
    if target.operating_system == crate::c_layout::TargetOperatingSystem::Windows {
        return Vec::new();
    }
    let mut seen = HashSet::default();
    let mut diagnostics = Vec::new();
    for function in &program.functions {
        for block in &function.blocks {
            for statement in &block.statements {
                let crate::mir::Statement::ForeignCall {
                    function: foreign,
                    span,
                    ..
                } = statement
                else {
                    continue;
                };
                if foreign.system_code != Some(crate::foreign::SystemCodeSource::WindowsLastError)
                    || !seen.insert(*span)
                {
                    continue;
                }
                let symbol = match &foreign.callee {
                    crate::mir::ForeignCallee::Symbol { symbol, .. } => symbol.as_str(),
                    crate::mir::ForeignCallee::Pointer(_) => "the function",
                };
                diagnostics.push(
                    Diagnostic::new(
                        WINDOWS_LAST_ERROR_CODE,
                        format!(
                            "the binding of `{symbol}` captures `SystemCodeSource::WindowsLastError`, which only Windows has, and this program builds for {}",
                            target.operating_system.display_name()
                        ),
                        *span,
                    )
                    .with_title("Windows Error Code Captured Off Windows")
                    .with_primary_label("Called Here")
                    .with_explanation(
                        "`#[CaptureSystemCode(SystemCodeSource::WindowsLastError)]` reads `GetLastError` after the call, which exists only on Windows. A call in a branch whose condition is false for the target is not built, so Windows bindings belong under `Platform::operatingSystem == OperatingSystem::Windows`.",
                    )
                    .with_help("call it inside `if (Platform::operatingSystem == OperatingSystem::Windows) { ... }`, or capture `SystemCodeSource::Errno` in the binding this platform uses"),
                );
            }
        }
    }
    diagnostics
}
