# Dylint

This is a separate Cargo workspace. Use its pinned nightly from `rust-toolchain.toml` to match `clippy_utils`. The root workspace checks do not run these UI tests.

Preserve diagnostic line numbers in `ui/` and the Rust 2021 examples in `test_fixture/`. Avoid applying the desktop workspace's bulk formatter to these fixtures.
