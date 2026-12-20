//! The interpreter runs a program with unsafe code in a host process of its
//! own (Decision 0148). A test names as that host the `doriac` executable
//! Cargo builds with it, so the host is always the build under test.

pub fn register() {
    doriac::mir_interpreter::set_host_executable(env!("CARGO_BIN_EXE_doriac").into());
}
