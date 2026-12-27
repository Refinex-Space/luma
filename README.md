> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

<img src="./assets/brand/fjord.svg" alt="" width="88">

# Luma

[English](./README.md) | [简体中文](./README.zh-CN.md)

**Built for the AI coding era.**

Luma is an independent, AI-native developer workbench built on [Zed](https://github.com/zed-industries/zed). It brings code navigation, Git review, and the terminal into one Rust and GPUI desktop app. Open the code an agent changed, follow a symbol to its definition, and review the diff without leaving the project.

*Native performance. Professional Git. Agent freedom.*

[![Editor license: GPL-3.0-or-later](https://img.shields.io/badge/editor-GPL--3.0--or--later-blue)](./LICENSE-GPL)

Luma uses the [Fjord mark](./assets/brand/README.md) and its own desktop application identifiers. The Cargo package and development binary retain the name `zed`. The source package is `zed` version `1.41.0`, on the `dev` channel. [Package manifest](./crates/zed/Cargo.toml) · [Channel file](./crates/zed/RELEASE_CHANNEL)

## What works in the current source tree

| Area | Available in Luma |
| --- | --- |
| Editing and files | GPU-accelerated GPUI editor, project tree, file finder, image viewing, and Markdown preview. [Editor](./crates/editor) · [Project panel](./crates/project_panel) · [Image viewer](./crates/image_viewer) · [Markdown preview](./crates/markdown_preview) |
| Code navigation | Tree-sitter syntax and structure, plus language server features such as go to definition, find references, and workspace symbols. Available commands depend on the language server. [Language support](./crates/language) · [LSP](./crates/lsp) |
| Code Quality | Local SonarLint Core checks run automatically in trusted project folders. Use the Code Quality panel for rule details, supported fixes and optional Agent drafts. [Usage and limits](./docs/src/code-quality.md) · [Build the offline bundle](./docs/src/development/code-quality-bundle.md) |
| Database preview | Explore SQL objects, Redis keys and Elasticsearch indices in a native panel. Run bounded queries and review changes. [Usage and limits](./docs/src/database.md) |
| Browser preview | Open Chromium in a workspace tab, inspect a development page, preview CSS and share one local tab with a compatible chat or an approved MCP client. Install the separate runtime with `node script/install-browser.mjs`. [Browser guide](./docs/src/browser.md) · [MCP setup](./tooling/browser/MCP.md) · [Runtime](./docs/src/development/browser.md) |
| Git | Stage changes, commit, switch branches, compare a branch against its base, review diffs, browse the commit graph, resolve conflicts, and manage linked worktrees. [Git UI](./crates/git_ui) · [Worktree operations](./crates/git_ui_core) |
| Prompt enhancement | Use the sparkle next to the attachment button to revise a draft in place. You can restore the original or edit the result before sending. [Models and privacy](./docs/src/ai/prompt-enhancer.md) |
| Terminal and agents | Use Codex, Claude Code, OpenCode or an Agent Client Protocol (ACP) connection in the Agent Panel. Run CLIs and shells in separate Alacritty-based terminal threads. [Terminal](./crates/terminal) · [Agent UI](./crates/agent_ui) · [ACP threads](./crates/acp_thread) |
| Extensions | A Wasmtime host runs WebAssembly extensions. Language support, themes, and other contributions depend on what each extension provides. [Extension host](./crates/extension_host) · [Extension API](./crates/extension_api) |

## Run your coding agent

Open one trusted local project folder outside a shared session. In **Settings → AI → Agent Connections**, check the runtime. In the Agent Panel, choose **New Thread**, select the agent and choose **Chat**. Review the account, model and permissions before sending. You can [share an editor selection or a resource](./docs/src/ai/tools.md) with a compatible chat and revoke access under **Session details → Tools**.

| Agent | Chat | Terminal command |
| --- | --- | --- |
| [Codex](https://developers.openai.com/codex/cli) | Codex App Server with ChatGPT or an API key managed by Codex | `codex` |
| [Claude Code](https://code.claude.com/docs/en/cli-reference) | Claude Agent SDK with an Anthropic API key. Use the CLI for a personal subscription. | `claude` |
| [OpenCode](https://opencode.ai/docs/cli/) | OpenCode 2 Server with a provider configured in OpenCode | `opencode` |

For [ACP agents](./docs/src/ai/external-agents.md), install an adapter under **External Agents**. Known adapters for the same product appear under **Advanced connections**. Reopen each chat with its original connection. Earlier built-in conversations open as [read-only history](./docs/src/ai/zed-agent.md). Use **Create handoff draft** to review the last exchange before sending it to another agent. A handoff never transfers permissions.

Choose **New terminal session** under an agent to run its installed CLI. The CLI manages sign-in, billing, tools and history. Optional IDE pairing shares only the indexed file count after approval. **New Thread → Terminal** opens an ordinary shell. Only that shell uses `agent.terminal_init_command` on creation or recreation.

[Chat setup](./docs/src/ai/native-runtimes.md) · [Terminal Threads](./docs/src/ai/terminal-threads.md) · [Parallel agents and worktrees](./docs/src/ai/parallel-agents.md) · [Runtime capabilities and tool migration](./docs/src/development/agent-runtimes.md)

## Build and run from source

Install Git and [rustup](https://rustup.rs/). On Windows, use the MSVC Rust host toolchain and open Developer PowerShell after installing the C++ tools below.

```sh
git clone https://github.com/Refinex-Space/luma.git
cd luma
rustup toolchain install --no-self-update
```

These commands also work in PowerShell. From the repository root, rustup selects **Rust 1.100.0** and installs the components and targets in [`rust-toolchain.toml`](./rust-toolchain.toml). Cargo uses [`Cargo.lock`](./Cargo.lock) to resolve dependencies, including pinned Git revisions. A normal clone contains the project assets and needs no submodule or Git LFS initialization.

### System requirements

| Platform | Configuration in this repository | Local build requirements |
| --- | --- | --- |
| macOS | Apple Silicon and Intel Darwin targets. Deployment target `12.0`. | Full Xcode with command-line tools, the Metal toolchain, and CMake. Use Xcode 26 or newer for bundling. [macOS build notes](./docs/src/development/macos.md) |
| Windows | x86_64 and ARM64 MSVC targets. | Visual Studio or Build Tools with **Desktop development with C++**, target-specific MSVC and Spectre-mitigated libraries, Windows SDK 10.0.20348.0 or newer for compilation, and CMake on `PATH`. A Direct3D 11-capable GPU is required to run the editor. [Windows build notes](./docs/src/development/windows.md) |
| Linux | x86_64 and ARM64 GNU targets. | GCC or Clang, CMake, and the development libraries in [`script/linux`](./script/linux), including ALSA, Fontconfig, Wayland/X11, and OpenSSL. Use a graphical session with Vulkan-capable drivers. [Linux build notes](./docs/src/development/linux.md) · [Linux runtime notes](./docs/src/linux.md) |

The [upstream support matrix](./docs/src/installation.md#system-requirements) applies to Zed releases. The dev-profile build compiled and opened the editor on Apple Silicon with Xcode 26.3. Intel macOS, Windows, Linux, release builds, and packaging remain unverified.

### Prepare the host

- **macOS** · Open Xcode once to finish setup. Use `xcode-select --install` if the command-line tools are missing. Install CMake with `brew install cmake` and run `cmake --version` in the terminal you will use for Cargo. Check that `xcrun --sdk macosx metal --version` runs. If Xcode 26 reports a missing Metal Toolchain, run `xcodebuild -downloadComponent MetalToolchain` and repeat the check.
- **Windows** · For an x86_64 build, use Developer PowerShell with the x64 tools loaded. Make sure `git`, `cargo`, and `cmake` are on `PATH`. The [editor build script](./crates/zed/build.rs) downloads the ConPTY runtime. If resource compilation cannot find `rc.exe`, set `$env:ZED_RC_TOOLKIT_PATH` to the Windows SDK directory that contains it.
- **Linux** · Run `./script/linux` from the repository root to install the dependencies for your distribution. The script invokes the system package manager. If your distribution is absent from the script, use its package lists as a reference.

### Launch the editor

Run these commands from the repository root on any of the three platforms. Choose one profile at a time.

```sh
cargo run --locked -p zed --bin zed -- --user-data-dir target/luma-dev-data
cargo run --locked --release -p zed --bin zed -- --user-data-dir target/luma-dev-data
```

The first command uses Cargo's dev profile. The second builds and runs the optimized editor. The `zed` crate is the workspace default and its desktop entry point needs no extra feature flag. Debug builds read assets from the checkout. Release builds embed them. `--user-data-dir` gives the development build a separate settings and data directory.

Local editing needs no service credentials or environment file. Leave `RUSTFLAGS` and `CARGO_ENCODED_RUSTFLAGS` unset unless you need a custom toolchain configuration, so Cargo can apply the target flags in [`.cargo/config.toml`](./.cargo/config.toml).

For a development build with local analysis, run `python3 script/prepare-code-quality --output target/debug/code-quality` with a JDK 17+ on the build machine. The desktop packaging scripts prepare this bundle automatically. Luma integrates independently licensed SonarSource components. This integration has no official SonarSource endorsement.

### Local user data

Without `--user-data-dir`, Luma starts with its own profile. It does not import or move settings, databases, or extensions from Zed. Project files under `.zed/` still apply to both editors.

| Platform | Settings | Data and extensions |
| --- | --- | --- |
| macOS | `~/.config/luma` | `~/Library/Application Support/Luma` |
| Windows | `%APPDATA%\Luma` | `%LOCALAPPDATA%\Luma` |
| Linux and FreeBSD | `$XDG_CONFIG_HOME/luma` (normally `~/.config/luma`) | `$XDG_DATA_HOME/luma` (normally `~/.local/share/luma`) |

To reuse a dedicated Luma profile, close Luma and start the editor binary with `--user-data-dir <directory>`. The directory contains `config/`, `db/`, and `extensions/`. Avoid pointing it at Zed's data. Cache and state paths remain application-wide. Logs use `~/Library/Logs/Luma/Luma.log` on macOS and `logs/Luma.log` under the data directory elsewhere.

## Updates and proxy settings

Official stable builds check [Luma releases](https://github.com/Refinex-Space/luma/releases) at startup and hourly. Luma verifies the package size and SHA-256 before installing. Restart when prompted. Turn off **Auto Update** to check manually. Development and package-managed builds open the releases page instead.

In **Settings → Network → Proxy**, leave the field empty for automatic detection or enter a URL such as `http://127.0.0.1:7890`. Restart Luma. Updates, agents and local terminals use this setting. Use `NO_PROXY` for exceptions.

Maintainers can run [Luma Release](./.github/workflows/luma-release.yml) on `main` with the Cargo version prefixed by `v`. The publish job needs `contents: write` via the built-in GitHub token. No store account or personal token is required. The macOS package has an ad hoc signature without notarization and the Windows installer is unsigned. Both systems may block the first launch.

## Build binaries and packages

To compile without launching, choose the dev or release build.

```sh
cargo build --locked -p zed --bin zed
cargo build --locked --release -p zed --bin zed
```

With Cargo's default target directory and the host architecture, these commands produce `target/debug/zed` and `target/release/zed`. Windows adds `.exe`. Supplying `--target` adds the target triple to the output path. These are editor binaries. Desktop bundles and installers also contain the CLI and other platform resources.

The scripts below produce **Luma development artifacts**. They use [bundle-specific Cargo settings](./.cargo/bundle-config.toml), generate third-party notices, and may download build tools or bundled components. The inherited [bundling workflow](./.github/workflows/run_bundling.yml) records the target and artifact paths.

### macOS app and DMG

Use Xcode 26 or newer with macOS SDK 26 or newer, CMake, and Node.js with `npm`. [`script/bundle-mac`](./script/bundle-mac) installs the upstream `cargo-bundle` fork if needed and includes the GPL license in the disk image. From the repository root, choose a target.

```bash
env -u SENTRY_AUTH_TOKEN ./script/bundle-mac aarch64-apple-darwin
env -u SENTRY_AUTH_TOKEN ./script/bundle-mac x86_64-apple-darwin
```

For the checked-in `dev` channel, the app is staged at `target/<target-triple>/release/dmg/Luma Dev.app` with bundle ID `com.refinex.luma-Dev`. The disk images are `target/aarch64-apple-darwin/release/Luma-aarch64.dmg` and `target/x86_64-apple-darwin/release/Luma-x86_64.dmg`. The script builds one architecture per invocation. Its final remote-server step still reads from `release/` after a `-d` build, so use the Cargo dev command for local debugging.

Local builds use ad hoc signing by default. Distribution requires a Luma signing identity, provisioning profile and notarization credentials.

### Windows installer

The installer script expects PowerShell 7, **Visual Studio 2022 Community** at its hard-coded path, Windows SDK **10.0.26100.0** for `MakeAppx.exe`, and **Inno Setup 6** at its default path. For ARM64, also install the ARM64 MSVC tools and libraries. The script creates a helper AppX for the Explorer context menu and an Inno Setup installer.

In a dedicated local PowerShell session, set a temporary `GITHUB_ENV` file. [`script/bundle-windows.ps1`](./script/bundle-windows.ps1) writes the installer path to it even outside GitHub Actions. Choose one architecture.

```powershell
$env:GITHUB_ENV = (New-TemporaryFile).FullName
.\script\bundle-windows.ps1 -Architecture x86_64
.\script\bundle-windows.ps1 -Architecture aarch64
```

The Cargo output is `target/<target-triple>/release/zed.exe`. The local installer is `target/Luma-x86_64.exe` or `target/Luma-aarch64.exe`. It installs `Luma.exe`. Match the Appx publisher to the distribution certificate before signing.

### Linux archives

Install the system dependencies above. Bundling uses Clang, LLD 12 or newer, LLVM tools such as `llvm-objcopy`, `envsubst`, and a musl toolchain for the remote server. If Clang does not resolve an absolute `ld.lld` path, set `LLD` to the installed linker. The inherited Linux jobs also bootstrap the WASI SDK.

```bash
./script/download-wasi-sdk
./script/bundle-linux --skip-sentry
```

On the corresponding native hosts, the desktop archives are `target/release/luma-linux-x86_64.tar.gz` and `target/release/luma-linux-aarch64.tar.gz`. The archive contains a CLI under `bin/luma` and the editor under `libexec/luma-editor`. The target system supplies glibc, graphics drivers, and desktop libraries. The repository also carries upstream [Flatpak](./script/flatpak/bundle-flatpak) and [Snap](./script/snap-build) packaging scripts.

## Repository layout

| Path | Responsibility |
| --- | --- |
| [`crates/zed`](./crates/zed), [`crates/cli`](./crates/cli), [`assets`](./assets) | Desktop entry point, command-line launcher, and shared application assets. |
| [`crates/workspace`](./crates/workspace), [`crates/project`](./crates/project), [`crates/worktree`](./crates/worktree) | Window and pane state, project services, and project file trees. |
| [`crates/editor`](./crates/editor), [`crates/project_panel`](./crates/project_panel), [`crates/file_finder`](./crates/file_finder) | Editor surface, project tree, and file search. |
| [`crates/git`](./crates/git), [`crates/git_ui`](./crates/git_ui), [`crates/git_ui_core`](./crates/git_ui_core) | Git operations, review interfaces, and linked worktree management. |
| [`crates/terminal`](./crates/terminal), [`crates/terminal_view`](./crates/terminal_view), [`crates/agent_ui`](./crates/agent_ui) | Terminal backend and UI, plus agent and Terminal Threads. |
| [`crates/language`](./crates/language), [`crates/lsp`](./crates/lsp), [`crates/extension_host`](./crates/extension_host) | Language infrastructure, language server transport, and the WebAssembly extension runtime. |
| [`crates/ui`](./crates/ui), [`Cargo.toml`](./Cargo.toml) | Shared UI components and the workspace's pinned GPUI dependency. |
| [`script`](./script), [`.github/workflows`](./.github/workflows) | Build, lint, and packaging scripts, plus inherited CI definitions. |

## Contributor checks

Start with the changed crates. The example below checks Git code and runs the Git UI crate's GPUI tests.

```sh
cargo fmt --check -p git -p git_ui
cargo check --locked -p git -p git_ui
cargo test --locked -p git -p git_ui
```

Run `./script/clippy -p git_ui` on macOS or Linux, or `.\script\clippy.ps1 -p git_ui` in PowerShell. For workspace-wide checks, the inherited [test workflow](./.github/workflows/run_tests.yml) uses `cargo fmt --all -- --check` and `cargo nextest run --workspace --no-fail-fast --no-tests=warn` with platform-specific setup. Some suites need extra services such as PostgreSQL. The workflow orchestrator is restricted to upstream owners, and several jobs require upstream runners.

## Roadmap

- **Independent distribution.** Migrate the application name, icons, bundle IDs, settings paths, and release infrastructure. Validate builds on Apple Silicon, Windows x86_64, and Linux before publishing platform packages.
- **Git review.** Develop a Git workbench informed by JetBrains IDE workflows. Improve how branch management, commit history, diffs, and conflict resolution fit together.
- **Agent terminals.** Build on Terminal Threads with a Luma terminal manager for session switching and recovery, plus clearer worktree assignment and lifecycle controls for parallel CLI work.
- **Editing and navigation.** Refine project browsing and preview. Improve Java navigation with the [Java extension and JDTLS](./docs/src/languages/java.md) as a starting point.
- **Maintenance.** Simplify secondary features, measure resource use, and keep upstream changes and extension updates practical to integrate.

## Upstream and licensing

Luma evolves independently from [Zed](https://github.com/zed-industries/zed). Thanks to Zed Industries and the Zed contributors for the editor, its tooling, and the upstream code on which this project is built.

The editor is licensed under [GPL-3.0-or-later](./LICENSE-GPL). Components marked [Apache-2.0](./LICENSE-APACHE) follow their own manifests and retain their upstream copyright notices. Third-party assets carry separate notices, including [themes](./assets/themes/LICENSES) and [icons](./assets/icons/LICENSES). Packaging uses [`cargo-about` configuration](./script/licenses/zed-licenses.toml) and the [license generation script](./script/generate-licenses) to collect these notices and dependency licenses.

The source includes the Zed extension API and runtime. The Zed extension catalog, ACP registry, hosted AI, collaboration, and remote development services each have their own access requirements. Service compatibility and access for Luma remain unverified. [Upstream product terms](./legal/zed-product-terms.md) · [Third-party terms](./legal/third-party-terms.md)
