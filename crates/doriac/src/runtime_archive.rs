// Shared by the build script, which prepares the bundled runtime archives,
// and by the tests that compare those archives with a clean build.

/// Gives the C library functions a runtime archive carries private names.
///
/// Rust adds its own copy of `cbrt`, `fmod`, `round` and other C math
/// functions to every static library. The archive comes before the C library
/// in a link, so those copies would answer a program's calls to C. Under
/// names of the runtime's own they serve only the code inside the archive.
fn privatize_c_functions(archive: &std::path::Path, target: &str) {
    let bytes = std::fs::read(archive)
        .unwrap_or_else(|error| panic!("runtime archive at {}: {error}", archive.display()));
    let names = c_function_names(&bytes, target);
    if names.is_empty() {
        return;
    }
    let mark = c_symbol_mark(target);
    let list = archive.with_extension("names");
    let renames = names
        .iter()
        .map(|name| format!("{mark}{name} {mark}doria_rt_{name}\n"))
        .collect::<String>();
    std::fs::write(&list, renames).expect("writing the runtime's private names");

    // The Rust toolchain's own tool, which reads the archives of every target.
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let printed = std::process::Command::new(rustc)
        .args(["--print", "sysroot", "--print", "host-tuple"])
        .output()
        .expect("asking rustc for its directory");
    let printed = String::from_utf8(printed.stdout).expect("rustc prints UTF-8");
    let mut printed = printed.lines();
    let (Some(sysroot), Some(host)) = (printed.next(), printed.next()) else {
        panic!("rustc did not name its directory and host");
    };
    let sysroot = std::path::Path::new(sysroot);
    let tool = sysroot
        .join("lib/rustlib")
        .join(host)
        .join("bin")
        .join(format!("rust-objcopy{}", std::env::consts::EXE_SUFFIX));
    let (library_path, folder) = if cfg!(windows) {
        ("PATH", "bin")
    } else if cfg!(target_os = "macos") {
        ("DYLD_LIBRARY_PATH", "lib")
    } else {
        ("LD_LIBRARY_PATH", "lib")
    };
    let output = std::process::Command::new(&tool)
        .env(library_path, sysroot.join(folder))
        .arg(format!("--redefine-syms={}", list.display()))
        .arg(archive)
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "{}: {error}\nhelp: reinstall the Rust toolchain, which includes this tool",
                tool.display()
            )
        });
    assert!(
        output.status.success(),
        "renaming the runtime's C functions failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_file(&list).expect("removing the runtime's private names");
}

/// What a target puts before the name of a C function.
fn c_symbol_mark(target: &str) -> &'static str {
    if target.ends_with("-apple-darwin") {
        "_"
    } else {
        ""
    }
}

/// The C library functions an archive defines, by their C names. The
/// runtime's own functions start with `dr_`, compiler support routines with
/// `_`, and Rust's with `_` or `rust_`.
fn c_function_names(archive: &[u8], target: &str) -> Vec<String> {
    let mark = c_symbol_mark(target);
    let mut names = archive_symbols(archive)
        .into_iter()
        .filter_map(|symbol| symbol.strip_prefix(mark))
        .filter(|name| {
            !["dr_", "doria_rt_", "rust_", "_"]
                .iter()
                .any(|own| name.starts_with(own))
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
        .map(str::to_string)
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

/// The symbols an archive's index lists, which are those a linker finds.
fn archive_symbols(archive: &[u8]) -> Vec<&str> {
    let index = archive
        .strip_prefix(b"!<arch>\n")
        .expect("the runtime is an archive");
    let name = std::str::from_utf8(&index[..16]).expect("an archive member's name");
    let size = std::str::from_utf8(&index[48..58])
        .ok()
        .and_then(|size| size.trim_end().parse::<usize>().ok())
        .expect("an archive member's size");
    let content = &index[60..60 + size];
    let word = |content: &[u8]| <[u8; 4]>::try_from(&content[..4]).expect("four bytes");
    let names = if name.trim_end() == "/" {
        // Linux and Windows: a count, that many offsets, then the names.
        &content[4 + 4 * u32::from_be_bytes(word(content)) as usize..]
    } else if let Some(length) = name.strip_prefix("#1/") {
        // macOS: the member's name, a sized table, then the sized names.
        let length = length.trim_end().parse::<usize>().expect("a name's length");
        assert!(content[..length].starts_with(b"__.SYMDEF"));
        let content = &content[length..];
        let table = 4 + u32::from_le_bytes(word(content)) as usize;
        let size = u32::from_le_bytes(word(&content[table..])) as usize;
        &content[table + 4..table + 4 + size]
    } else {
        panic!("the runtime archive starts with `{name}`, which is not a symbol index");
    };
    names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| std::str::from_utf8(name).expect("a symbol's name"))
        .collect()
}

/// Whether the static runtime archive is one prelinked object. Other platforms
/// keep the archive cargo makes until prelinking is verified there.
fn prelinks_runtime(host: &str, target: &str) -> bool {
    target == "x86_64-unknown-linux-gnu" && host == target
}

/// Reduces a runtime archive to one object with the code its exported
/// functions reach. Linking a program then reads that object instead of every
/// member of every dependency. Sections stay separate, so the program's own
/// link still drops what it does not use.
fn prelink_runtime(archive: &std::path::Path) {
    use std::process::Command;
    let run = |command: &mut Command| {
        let output = command
            .output()
            .unwrap_or_else(|error| panic!("{command:?}: {error}\nhelp: install binutils"));
        assert!(
            output.status.success(),
            "prelinking the runtime failed: {command:?}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let bytes = std::fs::read(archive)
        .unwrap_or_else(|error| panic!("runtime archive at {}: {error}", archive.display()));
    // The runtime's own functions, and the support routines a code generator
    // may call.
    let mut exports = archive_symbols(&bytes)
        .into_iter()
        .filter(|name| name.starts_with("dr_") || name.starts_with("__"))
        .collect::<Vec<_>>();
    exports.sort();
    exports.dedup();
    let object = archive.with_extension("o");
    run(Command::new("ld")
        .args(["-r", "--gc-sections", "--unique", "--strip-debug", "-e"])
        .arg(exports[0])
        .args(exports.iter().map(|name| format!("--undefined={name}")))
        .arg("-o")
        .arg(&object)
        .arg(archive));
    std::fs::remove_file(archive).expect("replacing the runtime archive");
    run(Command::new("ar").arg("rcsD").arg(archive).arg(&object));
    std::fs::remove_file(&object).expect("removing the prelinked object");
}
