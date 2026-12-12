---
title: Building Luma for Linux
description: Build and run Luma from source on Linux.
---

# Building Luma for Linux

## Repository

Clone [Refinex-Space/luma](https://github.com/Refinex-Space/luma) and run the commands below from the repository root.

## Dependencies

- Install [rustup](https://www.rust-lang.org/tools/install)

- Install the necessary system libraries:

  ```sh
  script/linux
  ```

  If you prefer to install the system libraries manually, you can find the list of required packages in the `script/linux` file.

## Building from source

Once the dependencies are installed, you can build Luma using [Cargo](https://doc.rust-lang.org/cargo/).

For a debug build of the editor:

```sh
cargo run --locked -p zed --bin zed
```

And to run the tests:

```sh
cargo test --workspace
```

In release mode, the primary user interface is the `cli` crate. You can run it in development with:

```sh
cargo run -p cli
```

## Installing a development build

You can install a local build on your machine with:

```sh
./script/install-linux
```

The script installs the editor and a channel-specific launcher under `~/.local`. Use `~/.local/bin/luma-dev` for a Dev build or `~/.local/bin/luma` for a stable build.

## Wayland & X11

Luma supports X11 and Wayland. Set `WAYLAND_DISPLAY=''` to run in X11 mode on Wayland.

## Notes for packaging Luma {#notes-for-packaging-zed}

### Technical requirements

- Install the `crates/cli` binary as `bin/luma` under your installation prefix.
- Install the `crates/zed` binary as `libexec/luma-editor` or `lib/luma/luma-editor` under the same prefix.
- Set the release channel in `crates/zed/RELEASE_CHANNEL`. Stable uses the application ID `com.refinex.luma`. Dev, Preview, and Nightly add `-Dev`, `-Preview`, or `-Nightly`.
- Use the [bundle script](https://github.com/Refinex-Space/luma/blob/HEAD/script/bundle-linux) to check dependencies and generate the desktop entry from `crates/zed/resources/zed.desktop.in`.
- Leave `LUMA_AUTO_UPDATE` unset for distribution packages so the package manager controls [updates](../update.md).

### Other things to note

- Luma automatically installs versions of common developer tools, similar to rustup/rbenv/pyenv. This behavior is discussed [here](https://github.com/zed-industries/zed/issues/12589).
- Users can install extensions locally and from [zed-industries/extensions](https://github.com/zed-industries/extensions). Extensions may install additional tools such as language servers. Planned safety improvements are tracked [here](https://github.com/zed-industries/zed/issues/12358).
- Luma connects to several online services by default (AI, telemetry, collaboration). AI and our telemetry can be disabled by your users with their Luma settings or by patching our [default settings file](https://github.com/Refinex-Space/luma/blob/HEAD/assets/settings/default.json).
- Because of the points above, Luma currently does not work well with sandboxes. See [this discussion](https://github.com/zed-industries/zed/pull/12006#issuecomment-2130421220).

## Flatpak

> Luma's current Flatpak integration exits the sandbox on startup. Workflows that rely on Flatpak's sandboxing may not work as expected.

To build & install the Flatpak package locally follow the steps below:

1. Install Flatpak for your distribution as outlined [here](https://flathub.org/setup).
2. Run the `script/flatpak/deps` script to install the required dependencies.
3. Run `script/flatpak/bundle-flatpak`.
4. Now the package has been installed and has a bundle available at `target/release/{app-id}.flatpak`.

## Memory profiling

[`heaptrack`](https://github.com/KDE/heaptrack) is quite useful for diagnosing memory leaks. To install it:

```sh
$ sudo apt install heaptrack heaptrack-gui
$ cargo install cargo-heaptrack
```

Then, to build and run Luma with the profiler attached:

```sh
$ cargo heaptrack -b zed
```

When this Luma instance is exited, terminal output will include a command to run `heaptrack_interpret` to convert the `*.raw.zst` profile to a `*.zst` file which can be passed to `heaptrack_gui` for viewing.

## Perf recording

How to get a flamegraph with resolved symbols from a running Luma instance.
Use this when Luma is using a lot of CPU. It is not useful for hangs.

### During the incident

- Find the PID (process ID) using:
  `ps -eo size,pid,comm | grep luma-editor | sort | head -n 1 | cut -d ' ' -f 2`
  Or find the PID of `luma-editor` with the highest RAM usage in something
  like htop/btop/top.

- Install perf:
  On Ubuntu (derivatives) run `sudo apt install linux-tools`.

- Perf record:
  Run `sudo perf record -g --call-graph dwarf -p <pid you just found>`, wait a few seconds to gather data, then press Ctrl+C. You should now have a `perf.data` file.
  The `--call-graph dwarf` option records callers of every sampled function and unwinds through the `.eh_frame` data kept in stripped release binaries; plain `-g` does not work without frame pointers.

- Make the output file user owned:
  run `sudo chown $USER:$USER perf.data`

- Get build info:
  Run Luma again and type {#action zed::About} in the command palette to get the exact commit.

Keep `perf.data` alongside the exact commit.

### Later

If you have the matching unstripped Luma binary, continue with the `perf buildid-cache` step below.

Alternatively, rebuild the binary with symbols:

- Check out the commit found previously and modify `Cargo.toml`.
  Apply the following diff, then make a release build.

```diff
[profile.release]
-debug = "limited"
+debug = "full"
```

- Add the symbols to the perf database:
  `perf buildid-cache -v -a <path to release zed binary>`

- Resolve the symbols from the db:
  `perf inject -i perf.data -o perf_with_symbols.data`

- Install flamegraph:
  `cargo install cargo-flamegraph`

- Render the flamegraph:
  `flamegraph --perfdata perf_with_symbols.data`

## Troubleshooting

### Cargo errors claiming that a dependency is using unstable features

Try `cargo clean` and `cargo build`.
