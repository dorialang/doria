//! When the compiler opens the LLVM library.

#![cfg(all(feature = "llvm-backend", target_os = "linux"))]

/// Opening LLVM takes longer than checking a small program, so only an
/// optimized build may do it. A compiler with LLVM linked into it never opens
/// the library, and works on a machine without one.
#[test]
fn only_an_optimized_build_opens_llvm() {
    let is_open = || {
        let mapped = std::fs::read_to_string("/proc/self/maps").unwrap();
        mapped.contains("libLLVM")
    };
    let program =
        doriac::lower_source_to_mir("hello.doria", "function main(): void { echo \"Hello\"; }")
            .unwrap();
    doriac::codegen_cranelift::lower_mir_to_object(&program).unwrap();
    assert!(!is_open());
    doriac::codegen_llvm::lower_mir_to_object(&program).unwrap();
    assert_eq!(is_open(), cfg!(llvm_opened_on_first_use));
}
