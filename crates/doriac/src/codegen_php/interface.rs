//! PHP marker interfaces of Doria interfaces.

use super::hex_bytes;

/// The marker interface PHP output declares for an interface declaration.
/// Error and Displayable use the runtime's own markers.
pub(super) fn declaration_name(name: &str) -> String {
    match name {
        "Error" => "__DoriaErrorValue".to_string(),
        "Displayable" => "__DoriaDisplayable".to_string(),
        _ => format!("__DoriaContract_{}", hex_bytes(name.as_bytes())),
    }
}
