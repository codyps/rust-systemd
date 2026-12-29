use std::{env, process::Command};

/// Cargo's target runner only launches the top-level test binary. Use the
/// same emulator when a test starts another copy of itself.
pub fn current_test() -> Command {
    let exe = env::current_exe().unwrap();
    if let Some(runner) = env::var_os("RUST_SYSTEMD_TEST_RUNNER") {
        let mut command = Command::new(runner);
        command.arg(exe);
        command
    } else {
        Command::new(exe)
    }
}
