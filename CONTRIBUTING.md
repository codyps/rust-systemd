# Contributing

The workspace contains the safe `systemd` crate and the raw `libsystemd-sys`
bindings. Crate READMEs are also published on crates.io, so keep them focused on
installation, usage, examples, and API documentation.

Install a native libsystemd development package and pkg-config before building.
The default features require the capabilities of systemd 239. Tests using newer
`systemd_v*` features require a native library that supplies those APIs.

Run formatting, Clippy, and the workspace tests before submitting a change:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The integration tests need the native APIs and D-Bus services they exercise.
CI checks the supported feature combinations and native linking behavior.

See [.github/RELEASING.md](.github/RELEASING.md) for release preparation,
trusted publishing, and automation setup.

## Minimum libsystemd version

The [native compatibility workflow](.github/workflows/compatibility.yml)
runs the default workspace tests on AlmaLinux 8 with its packaged libsystemd
239 and a private D-Bus daemon. It runs on pull requests, pushes to `main`,
and manual dispatch, independently of release validation. AlmaLinux includes
backports, so this job complements the build workflow's API capability checks.

## Architecture tests

The [architecture workflow](.github/workflows/architectures.yml) runs the
default workspace suite on native Arm64, emulated ARMv7, and emulated
big-endian s390x for pull requests and pushes to `main`. Select **Run workflow**
to run all three manually. These jobs are independent of release validation.
The build workflow still checks the ARMv7 by-value ABI against C.

To reproduce an emulated run on Ubuntu 24.04, use the target job's environment
and steps in the workflow. Install its Rust target with `rustup target add`
and set `RUNNER_TEMP` to a fresh temporary directory. The sysroot script
downloads Ubuntu target libraries through APT without changing the host's
configured architectures. Run the tests on a host with a system bus.

Tests that spawn another copy of themselves should use `support::current_test()`.
Cargo's runner handles the initial process. The helper uses
`RUST_SYSTEMD_TEST_RUNNER` (a single emulator executable) for child processes.
Host tools such as `dbus-daemon` still run directly.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you shall be licensed as described in
[COPYING](COPYING), without any additional terms or conditions.
