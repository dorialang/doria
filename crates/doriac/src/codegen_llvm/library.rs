//! The LLVM library, which is opened when a build first needs it.
//!
//! Opening LLVM takes longer than checking a small program, and only
//! optimized builds use it. A compiler built with a shared LLVM on Unix
//! therefore has no reference to the library. Each LLVM function the compiler
//! can call is defined here as a jump to an address, and `load` fills in the
//! addresses. A compiler with LLVM linked into it leaves this module out.

use std::ffi::{c_uint, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::OnceLock;

use crate::backend::BackendError;
use crate::diagnostics::Diagnostic;
use crate::native_loader;
use crate::source::Span;

/// One LLVM function: its name and the address its definition jumps to.
struct Function {
    name: &'static str,
    address: &'static AtomicPtr<c_void>,
}

/// Defines each function as a jump that leaves every argument in place, and
/// lists them all in `FUNCTIONS`.
macro_rules! functions {
    ($($name:ident,)*) => {
        /// The definitions, whose signatures are those LLVM declares.
        #[allow(non_snake_case)]
        mod definitions {
            use super::{unavailable, AtomicPtr, c_void};

            $(pub(super) mod $name {
                use super::{unavailable, AtomicPtr, c_void};

                pub(in super::super) static ADDRESS: AtomicPtr<c_void> =
                    AtomicPtr::new(unavailable as *mut c_void);

                #[unsafe(naked)]
                #[no_mangle]
                extern "C" fn $name() {
                    super::super::jump_to!(ADDRESS)
                }
            })*
        }

        static FUNCTIONS: &[Function] = &[
            $(Function { name: stringify!($name), address: &definitions::$name::ADDRESS },)*
        ];
    };
}

#[cfg(target_arch = "x86_64")]
macro_rules! jump_to {
    ($address:ident) => {
        std::arch::naked_asm!("jmp qword ptr [rip + {}]", sym $address)
    };
}

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
macro_rules! jump_to {
    ($address:ident) => {
        std::arch::naked_asm!(
            "adrp x16, {0}@PAGE",
            "ldr x16, [x16, {0}@PAGEOFF]",
            "br x16",
            sym $address,
        )
    };
}

#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
macro_rules! jump_to {
    ($address:ident) => {
        std::arch::naked_asm!(
            "adrp x16, {0}",
            "ldr x16, [x16, :lo12:{0}]",
            "br x16",
            sym $address,
        )
    };
}

use jump_to;

include!("library/functions.rs");

/// Where a function leads that the library lacks, or that is called before
/// `load`. Either is a mistake in the compiler.
extern "C" fn unavailable() {
    eprintln!("doriac called an LLVM function that is not available");
    std::process::abort();
}

/// The names the LLVM 18.1 library goes by.
#[cfg(target_vendor = "apple")]
const NAMES: [&str; 1] = ["libLLVM.dylib"];
#[cfg(not(target_vendor = "apple"))]
const NAMES: [&str; 2] = ["libLLVM.so.18.1", "libLLVM-18.so"];

/// Opens LLVM for the life of the process. Every use of LLVM comes after it.
pub(super) fn load() -> Result<(), BackendError> {
    static LOADED: OnceLock<Result<(), String>> = OnceLock::new();
    LOADED.get_or_init(open).clone().map_err(not_opened)
}

fn not_opened(failures: String) -> BackendError {
    let message = format!("the LLVM 18.1 library could not be opened: {failures}");
    BackendError::from_diagnostics(vec![Diagnostic::new("B0001", message, Span::default())
        .with_title("LLVM Library Could Not Be Opened")
        .with_note("an optimized build needs the LLVM 18.1 library")
        .with_help(INSTALL)
        .with_help("build without `--release` to make a fast build, which does not use LLVM")])
}

#[cfg(target_vendor = "apple")]
const INSTALL: &str = "install LLVM 18.1 with `brew install llvm@18`";
#[cfg(not(target_vendor = "apple"))]
const INSTALL: &str =
    "install the LLVM 18.1 library, which is `libllvm18` on Debian and Ubuntu: `sudo apt install libllvm18`";

/// Looks in the folder of the LLVM this compiler was built with, and then
/// where the platform keeps its libraries.
fn open() -> Result<(), String> {
    let built_with = Path::new(env!("DORIA_LLVM_LIBRARY_DIR"));
    let mut failures = Vec::new();
    for folder in [built_with, Path::new("")] {
        for name in NAMES {
            match native_loader::open(&folder.join(name)).and_then(connect) {
                Ok(()) => return Ok(()),
                Err(failure) => failures.push(failure),
            }
        }
    }
    Err(failures.join("; "))
}

/// Tells the opened library from any other, also from one that replaced its
/// file under the same version.
pub(super) fn identity() -> Option<Vec<u8>> {
    let function = FUNCTIONS.iter().find(|it| it.name == "LLVMGetVersion")?;
    let path = native_loader::file_of(function.address.load(Ordering::Acquire))?;
    let file = path.metadata().ok()?;
    let modified = (file.modified().ok()?).duration_since(std::time::UNIX_EPOCH);
    let mut identity = path.into_os_string().into_encoded_bytes();
    identity.push(0);
    identity.extend(file.len().to_le_bytes());
    identity.extend(modified.ok()?.as_nanos().to_le_bytes());
    Some(identity)
}

/// Sends every function to its definition in `library`.
fn connect(library: *mut c_void) -> Result<(), String> {
    let version = native_loader::symbol(library, "LLVMGetVersion")?;
    // SAFETY: LLVM declares `LLVMGetVersion` with this signature.
    let version: extern "C" fn(&mut c_uint, &mut c_uint, &mut c_uint) =
        unsafe { std::mem::transmute(version) };
    let (mut major, mut minor, mut patch) = (0, 0, 0);
    version(&mut major, &mut minor, &mut patch);
    if (major, minor) != (18, 1) {
        return Err(format!("found LLVM {major}.{minor}.{patch}"));
    }
    for function in FUNCTIONS {
        // A library holds the targets it was built with, so some are missing.
        if let Ok(address) = native_loader::symbol(library, function.name) {
            function.address.store(address, Ordering::Release);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The failure names what to install and the build that needs no LLVM.
    #[test]
    fn a_missing_library_is_reported_with_its_remedy() {
        let error = not_opened("libLLVM: not found".to_string());
        let diagnostics = error.diagnostics.unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "B0001");
        assert!(diagnostics[0].message.ends_with("libLLVM: not found"));
        assert_eq!(diagnostics[0].helps.len(), 2);
    }

    #[test]
    fn the_opened_library_is_identified_by_its_file() {
        load().unwrap();
        let identity = String::from_utf8_lossy(&identity().unwrap()).into_owned();
        assert!(identity.contains("LLVM"), "{identity}");
    }

    /// The library this compiler is built with has every function of the
    /// backend. The others belong to targets it may lack, or were removed
    /// from LLVM before 18.1.
    #[test]
    fn the_library_defines_the_functions_of_the_backend() {
        load().unwrap();
        let missing = FUNCTIONS
            .iter()
            .filter(|function| {
                function.address.load(Ordering::Acquire) == unavailable as *mut c_void
            })
            .map(|function| function.name)
            .filter(|name| !name.starts_with("LLVMInitialize"))
            .collect::<Vec<_>>();
        let removed = [
            "LLVMAddLowerSwitchPass",
            "LLVMAddPromoteMemoryToRegisterPass",
            "LLVMRemarkVersion",
        ];
        assert_eq!(missing, removed);
    }
}
