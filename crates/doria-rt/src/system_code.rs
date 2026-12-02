//! The system code a foreign call leaves (Decision 0148 section 16).
//!
//! A declaration with `#[CaptureSystemCode]` calls `dr_v1_capture_system_code`
//! immediately after its foreign call, before any other code runs, and
//! `ForeignCall::lastSystemCode` reads the stored value with
//! `dr_v1_last_system_code`. Only the thread running Doria code runs Doria
//! code and its foreign calls (section 13), so the slot that thread writes
//! is its own. The value before any capturing call is 0.

use core::sync::atomic::{AtomicI64, Ordering};

static LAST_SYSTEM_CODE: AtomicI64 = AtomicI64::new(0);

// Capturing reads the C runtime's `errno`, so it exists only in archives that
// link a C runtime. The freestanding Windows archive links none (section 20):
// programs without foreign code link it, and they never capture, while a
// reference to the Universal CRT's `_errno` from it cannot resolve. Its
// condition is the one that makes the crate `no_std` and gives it the CRT
// support symbols in lib.rs.
#[cfg(not(all(
    windows,
    feature = "standalone-windows-support",
    not(test),
    panic = "abort"
)))]
pub mod capture {
    use super::{Ordering, LAST_SYSTEM_CODE};

    /// `SystemCodeSource::Errno`.
    pub const SOURCE_ERRNO: u32 = 0;
    /// `SystemCodeSource::WindowsLastError`.
    pub const SOURCE_WINDOWS_LAST_ERROR: u32 = 1;

    #[cfg(target_os = "macos")]
    extern "C" {
        fn __error() -> *mut i32;
    }

    #[cfg(target_os = "linux")]
    extern "C" {
        fn __errno_location() -> *mut i32;
    }

    #[cfg(windows)]
    extern "C" {
        // The Universal CRT's thread `errno`.
        fn _errno() -> *mut i32;
    }

    unsafe fn errno() -> i32 {
        #[cfg(target_os = "macos")]
        {
            *__error()
        }
        #[cfg(target_os = "linux")]
        {
            *__errno_location()
        }
        #[cfg(windows)]
        {
            *_errno()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            0
        }
    }

    /// `GetLastError` on Windows. Checking rejects a `WindowsLastError` capture
    /// emitted for another target, so elsewhere no call reaches it.
    fn windows_last_error() -> i64 {
        #[cfg(windows)]
        {
            i64::from(unsafe { crate::win32::GetLastError() })
        }
        #[cfg(not(windows))]
        {
            0
        }
    }

    /// Reads the code `source` names and stores it as the last system code.
    ///
    /// # Safety
    ///
    /// Called on the thread running Doria code, immediately after a foreign
    /// call returns.
    #[no_mangle]
    pub unsafe extern "C" fn dr_v1_capture_system_code(source: u32) {
        let code = match source {
            SOURCE_ERRNO => i64::from(errno()),
            SOURCE_WINDOWS_LAST_ERROR => windows_last_error(),
            _ => 0,
        };
        LAST_SYSTEM_CODE.store(code, Ordering::Relaxed);
    }
}

/// `ForeignCall::lastSystemCode`: the code the last capturing call stored.
#[no_mangle]
pub extern "C" fn dr_v1_last_system_code() -> i64 {
    LAST_SYSTEM_CODE.load(Ordering::Relaxed)
}
