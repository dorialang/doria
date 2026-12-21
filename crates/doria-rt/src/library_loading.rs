//! Loading a library with its own folder searched for the libraries it
//! depends on (Decision 0148 sections 19 and 22).
//!
//! `doriac` places the runtime files of a native library beside the
//! companion library that links it. On Linux and macOS the companion's
//! rpath names its own directory, so every loader finds them there. Windows
//! searches a library's own folder for its dependencies only when the load
//! asks for it, and a host that can only load a library by path, such as
//! PHP's `FFI::cdef`, does not ask. Such a host loads the library here
//! first: a later load of the same full path returns the module already
//! loaded, with its dependencies bound.

/// The library's own folder first, then the default directories.
#[cfg(windows)]
const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
#[cfg(windows)]
const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;

/// Loads the library at the absolute UTF-8 path of `length` bytes at `path`
/// for the life of the process, searching its own folder first for the
/// libraries it depends on. Returns 1 when the library is loaded and 0 when
/// it cannot be. On systems other than Windows the library's rpath already
/// names its folder, so this does nothing and returns 1.
///
/// # Safety
///
/// On Windows, `path` is readable for `length` bytes or is null.
#[no_mangle]
pub unsafe extern "C" fn dr_v1_load_library_with_folder_dependencies(
    path: *const u8,
    length: usize,
) -> u8 {
    #[cfg(windows)]
    {
        if path.is_null() {
            return 0;
        }
        let Ok(name) = crate::file_io::windows_path(core::slice::from_raw_parts(path, length))
        else {
            return 0;
        };
        let module = crate::win32::LoadLibraryExW(
            name.bytes.cast::<u16>(),
            core::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        );
        u8::from(!module.is_null())
    }
    #[cfg(not(windows))]
    {
        let _ = (path, length);
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(path: &str) -> u8 {
        unsafe { dr_v1_load_library_with_folder_dependencies(path.as_ptr(), path.len()) }
    }

    #[cfg(not(windows))]
    #[test]
    fn the_rpath_already_names_the_folder_outside_windows() {
        assert_eq!(load("/no/such/library.so"), 1);
        assert_eq!(
            unsafe { dr_v1_load_library_with_folder_dependencies(core::ptr::null(), 0) },
            1
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_library_stays_loaded_by_its_full_path() {
        let root = std::env::var("SystemRoot").expect("Windows names its system root");
        let path = format!("{root}\\System32\\version.dll");
        assert_eq!(load(&path), 1);
        let name = path
            .encode_utf16()
            .chain(core::iter::once(0))
            .collect::<Vec<u16>>();
        let module = unsafe { crate::win32::GetModuleHandleW(name.as_ptr()) };
        assert!(!module.is_null(), "{path} is loaded");
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_or_unreadable_path_loads_nothing() {
        let root = std::env::var("SystemRoot").expect("Windows names its system root");
        assert_eq!(load(&format!("{root}\\System32\\no-such-library.dll")), 0);
        assert_eq!(load("C:\\nul\0.dll"), 0);
        assert_eq!(
            unsafe { dr_v1_load_library_with_folder_dependencies(core::ptr::null(), 0) },
            0
        );
    }
}
