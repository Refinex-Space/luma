---
title: Building Luma for macOS
description: Build and run Luma from source on macOS.
---

# Building Luma for macOS

## Repository

Clone [Refinex-Space/luma](https://github.com/Refinex-Space/luma) and run the commands below from the repository root.

## Dependencies

- Install [rustup](https://www.rust-lang.org/tools/install)

- Install [Xcode](https://apps.apple.com/us/app/xcode/id497799835?mt=12) from the macOS App Store or from the [Apple Developer](https://developer.apple.com/download/all/) website. The Apple Developer download requires a developer account.

> Launch Xcode after installation and install the macOS components (the default option).

- Install [Xcode command line tools](https://developer.apple.com/xcode/resources/)

  ```sh
  xcode-select --install
  ```

- Ensure that the Xcode command line tools are using your newly installed copy of Xcode:

  ```sh
  sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer
  sudo xcodebuild -license accept
  ```

- Install `cmake` (required by [a dependency](https://docs.rs/wasmtime-c-api-impl/latest/wasmtime_c_api/))

  ```sh
  brew install cmake
  ```

Release bundling with `script/bundle-mac` requires the macOS 26 SDK or newer, provided by Xcode 26 or newer.
The bundled app requires macOS 12.0 (Monterey) or later.

## Building Luma from Source

Once you have the dependencies installed, you can build Luma using [Cargo](https://doc.rust-lang.org/cargo/).

For a debug build:

```sh
cargo run --locked -p zed --bin zed
```

For a release build:

```sh
cargo run --locked --release -p zed --bin zed
```

To build a smaller local executable using the macOS bundle's optimization settings, run

```sh
node script/stage-mac-runtime.mjs --build
target/luma-runtime/zed
```

This uses the [Cargo profile](https://doc.rust-lang.org/cargo/reference/profiles.html) in `.cargo/bundle-config.toml`. The editor, language, project and GPUI crates keep optimization level 3. The script reads the executable location from [Cargo's build messages](https://doc.rust-lang.org/cargo/reference/external-tools.html#json-messages), so a custom target directory also relocates `luma-runtime`. To stage a regular release you already built, omit `--build` or pass explicit input and output paths.

The staging command removes local symbols from the copy, verifies the Mach-O build UUID and checks the linker signature when present. Repeating the command keeps an identical executable in place. It accepts linker output before application signing. Keep the original Cargo output and its object files for debugging. See [Apple’s guide to matching debug symbols to builds](https://developer.apple.com/documentation/xcode/building-your-app-to-include-debugging-information).

The local release install path in `script/bundle-mac -i` also stages the editor before bundle signing. Distribution builds keep their existing debug symbol extraction and signing steps.

To measure first launches, run `node script/stage-mac-runtime.mjs --build --startup-probe` and then `node script/bench-search.mjs --release --mixed --desktop-only --local-runtime --rounds 5 --fresh-executable <commit>` with the default target directory. Each run creates a fresh executable outside the writable test profile before starting the clock. Omit `--fresh-executable` to reuse the binary with a new profile per process. The probe draws a hidden workspace and checks editor input. macOS file caches remain enabled. Rebuild without `--startup-probe` for everyday use.

And to run the tests:

```sh
cargo test --workspace
```

## Visual Regression Tests

Luma includes visual regression tests that capture screenshots of real Luma windows and compare them against baseline images. These tests require macOS with Screen Recording permission.

### Prerequisites

You must grant Screen Recording permission to your terminal:

1. Run the visual test runner once - macOS will prompt for permission
2. Or manually: System Settings > Privacy & Security > Screen Recording
3. Enable your terminal app (e.g., Terminal.app, iTerm2, Ghostty)
4. Restart your terminal after granting permission

### Running Visual Tests

```sh
cargo run -p zed --bin zed-visual-test-runner --features visual-tests
```

### Baseline Images

Baseline images are stored in `crates/zed/test_fixtures/visual_tests/` but are
**gitignored** to avoid bloating the repository. You must generate them locally
before running tests.

#### Initial Setup

Before making any UI changes, generate baseline images from a known-good state:

```sh
git checkout origin/main
UPDATE_BASELINE=1 cargo run -p zed --bin zed-visual-test-runner --features visual-tests
git checkout -
```

This creates baselines that reflect the current expected UI.

#### Updating Baselines

When UI changes are intentional, update the baseline images after your changes:

```sh
UPDATE_BASELINE=1 cargo run -p zed --bin zed-visual-test-runner --features visual-tests
```

> **Note:** In the future, baselines may be stored externally. For now, they
> remain local-only to keep the git repository lightweight.

## Sampling released builds

How to get a symbolicated CPU profile from a released (non-dev) Luma instance.
Use this when Luma is using a lot of CPU.

Released macOS binaries are stripped of local symbols, so `sample` and Instruments show raw addresses for most frames.
If you have matching debug symbols, use them to resolve the addresses in the profile.

### During the incident

- Run `sample <pid> 10 -f luma-sample.txt` (use the process ID for the Luma channel you are profiling).
- To identify the exact build, run {#action zed::About} from **Find Action** and copy the version and commit.

Keep `luma-sample.txt` alongside the exact version and commit.

### Later

You need matching debug symbols for this step.

- Find the binary UUID in the `Binary Images` section at the bottom of the sample output.
- Download the matching `zed.dwarf` from the Sentry project's Debug Files page by searching for that UUID.
- Resolve the addresses:
  `atos -o zed.dwarf -l <load address> <address...>`
  Each unresolved frame in the sample output prints its `load address` and absolute address.

To profile a released build on your own machine with full symbols, download the matching `zed.dwarf`, convert it into a `.dSYM` bundle Spotlight can index, and re-run `sample`:

```sh
mkdir -p Zed.dSYM/Contents/Resources/DWARF
cp zed.dwarf Zed.dSYM/Contents/Resources/DWARF/zed
```

Frames then resolve automatically, including file and line information.

## Troubleshooting

### Error compiling metal shaders

```sh
error: failed to run custom build command for gpui v0.1.0 (/Users/path/to/zed)`**

xcrun: error: unable to find utility "metal", not a developer tool or in PATH
```

Try `sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer`

If you're on macOS 26, try `xcodebuild -downloadComponent MetalToolchain`.
If that command fails, run `xcodebuild -runFirstLaunch` and try downloading the toolchain again.

### Cargo errors claiming that a dependency is using unstable features

Try `cargo clean` and `cargo build`.

### Error: 'dispatch/dispatch.h' file not found

If you encounter an error similar to:

```sh
src/platform/mac/dispatch.h:1:10: fatal error: 'dispatch/dispatch.h' file not found

Caused by:
  process didn't exit successfully

  --- stdout
  cargo:rustc-link-lib=framework=System
  cargo:rerun-if-changed=src/platform/mac/dispatch.h
  cargo:rerun-if-env-changed=TARGET
  cargo:rerun-if-env-changed=BINDGEN_EXTRA_CLANG_ARGS_aarch64-apple-darwin
  cargo:rerun-if-env-changed=BINDGEN_EXTRA_CLANG_ARGS_aarch64_apple_darwin
  cargo:rerun-if-env-changed=BINDGEN_EXTRA_CLANG_ARGS
```

This file is part of Xcode. Make sure the Xcode command line tools are installed and the path is set correctly:

```sh
xcode-select --install
sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer
```

Additionally, set the `BINDGEN_EXTRA_CLANG_ARGS` environment variable:

```sh
export BINDGEN_EXTRA_CLANG_ARGS="--sysroot=$(xcrun --show-sdk-path)"
```

Then clean and rebuild the project:

```sh
cargo clean
cargo run --locked -p zed --bin zed
```

### Tests failing due to `Too many open files (os error 24)`

This error seems to be caused by OS resource constraints. Installing and running tests with `cargo-nextest` should resolve the issue.

- `cargo install cargo-nextest --locked`
- `cargo nextest run --workspace --no-fail-fast`

## Tips & Tricks

### Avoiding continual rebuilds

If Luma continually rebuilds root crates, you may be opening the Luma codebase itself in your development build.

This causes problems because `cargo run` exports a bunch of environment
variables which are picked up by the `rust-analyzer` that runs in the development
build of Luma. These environment variables are in turn passed to `cargo check`, which
invalidates the build cache of some of the crates we depend on.

To avoid this, run the built binary against a different project, for example `cargo run ~/path/to/other/project`.

### Speeding up verification

If you build Luma frequently, macOS may keep verifying new builds, which can add a few seconds to each iteration.

To fix this, you can:

- Run `sudo spctl developer-mode enable-terminal` to enable the Developer Tools panel in System Settings.
- In System Settings, search for "Developer Tools" and add your terminal (e.g. iTerm or Ghostty) to the list under "Allow applications to use developer tools"
- Restart your terminal.

Thanks to the nextest developers for publishing [this](https://nexte.st/docs/installation/macos/#gatekeeper).
