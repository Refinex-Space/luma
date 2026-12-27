<img src="./assets/brand/fjord.svg" alt="" width="88">

# Luma

[English](./README.md) | [简体中文](./README.zh-CN.md)

**Built for the AI coding era.**

Luma 是基于 [Zed](https://github.com/zed-industries/zed) 独立演进的 AI 原生开发者工作台。它用 Rust 和 GPUI 把代码导航、Git 审查和终端放进同一个桌面应用。打开智能体改过的代码，跳转到符号定义，再逐项检查差异，这些操作都可以在当前项目里完成。

*Native performance. Professional Git. Agent freedom.*

[![编辑器许可证：GPL-3.0-or-later](https://img.shields.io/badge/editor-GPL--3.0--or--later-blue)](./LICENSE-GPL)

Luma 使用 [Fjord 标识](./assets/brand/README.md)和独立的桌面应用标识符。开发构建仍生成名为 `zed` 的二进制文件。源码中的包名是 `zed`，版本为 `1.41.0`，发布渠道为 `dev`。[包清单](./crates/zed/Cargo.toml) · [渠道配置](./crates/zed/RELEASE_CHANNEL)

## 当前源码已有的能力

| 领域 | Luma 提供的能力 |
| --- | --- |
| 编辑与文件管理 | GPU 加速的 GPUI 编辑器、项目树、文件搜索、图片查看和 Markdown 预览。[编辑器](./crates/editor) · [项目面板](./crates/project_panel) · [图片查看器](./crates/image_viewer) · [Markdown 预览](./crates/markdown_preview) |
| 代码导航 | Tree-sitter 提供语法和结构信息，语言服务器提供定义跳转、引用查找、工作区符号搜索等功能。具体可用命令取决于语言服务器。[语言支持](./crates/language) · [LSP](./crates/lsp) |
| 代码质量 | 在可信项目目录中自动运行本地 SonarLint Core 分析。在 Code Quality 面板查看规则、应用官方修复或把问题添加到 Agent 草稿。[使用与限制](./docs/src/code-quality.md#zh) · [构建离线组件](./docs/src/development/code-quality-bundle.md#zh) |
| 数据库预览版 | 在原生面板浏览 SQL 对象、Redis 键和 Elasticsearch 索引，执行有界查询并审查变更。[使用说明与限制](./docs/src/database.md) |
| 浏览器预览版 | 在工作区标签页使用 Chromium，点选批注、预览 CSS 变更，向支持工具的对话或已授权的 MCP 客户端共享一个本地页面。先执行 `node script/install-browser.mjs` 安装独立运行时。[使用说明](./docs/src/browser.md#zh) · [MCP 接入](./tooling/browser/MCP.md) · [开发说明](./docs/src/development/browser.md) |
| Git | 暂存、提交、切换分支、与基准分支比较、审查 Diff、浏览提交图、解决冲突，以及管理关联的 Git Worktree。[Git 界面](./crates/git_ui) · [Worktree 操作](./crates/git_ui_core) |
| 提示词强化 | 点击附件按钮旁的星光图标，结合相关上下文改写草稿。发送前可以继续编辑或恢复原稿。[模型选择与隐私](./docs/src/ai/prompt-enhancer.md#zh) |
| 终端与智能体 | 在智能体面板使用 Codex、Claude Code、OpenCode 或兼容 Agent Client Protocol（ACP）的智能体。CLI 和 Shell 在基于 Alacritty 的独立终端会话中运行。[终端](./crates/terminal) · [Agent 界面](./crates/agent_ui) · [ACP 线程](./crates/acp_thread) |
| 扩展 | Wasmtime 运行 WebAssembly 扩展。语言支持、主题和其他能力由各扩展提供。[扩展宿主](./crates/extension_host) · [扩展 API](./crates/extension_api) |

## 选择智能体连接

打开一个可信、未共享的本地项目文件夹。在“设置 → AI → 智能体连接”检查运行时，然后在智能体面板选择“新建会话 → 智能体名称 → 对话”。发送前核对账号、模型和权限。可以向支持工具的对话[共享编辑器选区或资源](./docs/src/ai/tools.md)，也可以在“会话详情 → 工具”撤销访问。

| 智能体 | 对话 | 终端命令 |
| --- | --- | --- |
| [Codex](https://developers.openai.com/codex/cli) | Codex App Server 使用 Codex 管理的 ChatGPT 登录或 API 密钥。 | `codex` |
| [Claude Code](https://code.claude.com/docs/en/cli-reference) | Claude Agent SDK 需要 Anthropic API 密钥。个人订阅请使用 CLI。 | `claude` |
| [OpenCode](https://opencode.ai/docs/cli/) | OpenCode 2 Server 使用在 OpenCode 中配置的提供方。 | `opencode` |

在“外部智能体”安装 [ACP 适配器](./docs/src/ai/external-agents.md)。同一产品的已知适配器列在“高级连接”下。重新打开会话时沿用原连接。旧版内置智能体的会话保留为[只读历史](./docs/src/ai/zed-agent.md)。要把最后一轮对话交给其他智能体，先选择“创建交接草稿”，核对内容后再发送。新会话不继承旧授权。

## 在终端运行编程智能体

在智能体名称下选择“新建终端会话”，直接运行已安装的 CLI。登录、计费、工具和历史由 CLI 及其提供方管理。可选的 IDE 配对只在逐次批准后提供项目索引中的文件总数。选择“新建会话 → 终端”会打开普通 Shell。只有创建或重建这种 Shell 时才会执行 `agent.terminal_init_command`。

[对话配置](./docs/src/ai/native-runtimes.md) · [终端会话](./docs/src/ai/terminal-threads.md) · [并行智能体与 Worktree](./docs/src/ai/parallel-agents.md) · [运行时能力和工具迁移](./docs/src/development/agent-runtimes.md)

## 从源码构建和运行

安装 Git 和 [rustup](https://rustup.rs/)。在 Windows 上使用 MSVC Rust 宿主工具链，装好下一节所列的 C++ 组件后，从 Developer PowerShell 执行命令。

```sh
git clone https://github.com/Refinex-Space/luma.git
cd luma
rustup toolchain install --no-self-update
```

以上命令也适用于 PowerShell。在仓库根目录，rustup 选用 [`rust-toolchain.toml`](./rust-toolchain.toml) 固定的 **Rust 1.100.0**，并安装其中声明的组件和目标。Cargo 按 [`Cargo.lock`](./Cargo.lock) 解析依赖，包括固定提交的 Git 依赖。普通克隆已包含项目资源，无需初始化 Git Submodule 或 Git LFS。

### 系统要求

| 平台 | 仓库已有配置 | 本地构建要求 |
| --- | --- | --- |
| macOS | Apple Silicon 和 Intel Darwin 目标，部署目标为 `12.0`。 | 完整的 Xcode、命令行工具、Metal 工具链，以及 CMake。打包使用 Xcode 26 或更新版本。[macOS 构建说明](./docs/src/development/macos.md) |
| Windows | x86_64 和 ARM64 MSVC 目标。 | Visual Studio 或 Build Tools，安装 **Desktop development with C++** 工作负载、目标架构对应的 MSVC 和 Spectre 缓解库、Windows SDK 10.0.20348.0 或更新版本，并将 CMake 加入 `PATH`。运行编辑器需要支持 Direct3D 11 的 GPU。[Windows 构建说明](./docs/src/development/windows.md) |
| Linux | x86_64 和 ARM64 GNU 目标。 | GCC 或 Clang、CMake，以及 [`script/linux`](./script/linux) 列出的开发库，包括 ALSA、Fontconfig、Wayland/X11 和 OpenSSL。运行时需要支持 Vulkan 的显卡驱动和图形会话。[Linux 构建说明](./docs/src/development/linux.md) · [Linux 运行要求](./docs/src/linux.md) |

[上游支持矩阵](./docs/src/installation.md#system-requirements)适用于 Zed 的发行版。已在 Apple Silicon 上使用 Xcode 26.3 完成 dev 构建并打开编辑器。Intel macOS、Windows、Linux、Release 构建和打包尚未实测。

### 准备构建环境

- **macOS** · 首次打开 Xcode，完成组件安装。缺少命令行工具时执行 `xcode-select --install`。用 `brew install cmake` 安装 CMake，再在运行 Cargo 的同一个终端执行 `cmake --version`。用 `xcrun --sdk macosx metal --version` 检查 Metal 编译器能否运行。如果 Xcode 26 提示缺少 Metal Toolchain，执行 `xcodebuild -downloadComponent MetalToolchain` 后再检查。
- **Windows** · 构建 x86_64 时，从已加载 x64 工具的 Developer PowerShell 运行，并确认 `git`、`cargo` 和 `cmake` 都在 `PATH` 中。[编辑器构建脚本](./crates/zed/build.rs)会下载 ConPTY 运行时。资源编译找不到 `rc.exe` 时，将 `$env:ZED_RC_TOOLKIT_PATH` 设为包含它的 Windows SDK 目录。
- **Linux** · 在仓库根目录执行 `./script/linux`，脚本会调用系统包管理器安装对应发行版的依赖。其他发行版可以参考脚本中的软件包列表。

### 启动编辑器

以下命令在三种平台上均从仓库根目录执行。按需选择一种构建模式。

```sh
cargo run --locked -p zed --bin zed -- --user-data-dir target/luma-dev-data
cargo run --locked --release -p zed --bin zed -- --user-data-dir target/luma-dev-data
```

第一条使用 Cargo 的 dev profile，第二条编译并运行优化后的编辑器。`zed` 是工作区的默认包，桌面入口无需额外的 feature flag。Debug 构建从源码目录读取资源，Release 构建会将资源嵌入程序。`--user-data-dir` 为开发版指定独立的设置和数据目录。

本地编辑无需服务凭据或环境变量文件。常规构建保持 `RUSTFLAGS` 和 `CARGO_ENCODED_RUSTFLAGS` 未设置，以便 Cargo 使用 [`.cargo/config.toml`](./.cargo/config.toml) 中的平台参数。

开发版要启用本地分析，请在构建机准备 JDK 17+，运行 `python3 script/prepare-code-quality --output target/debug/code-quality`。桌面打包脚本会自动准备离线组件。Luma 独立集成 SonarSource 相关组件，未获得 SonarSource 官方认证。

### 本地用户数据

未指定 `--user-data-dir` 时，Luma 使用自己的用户目录，首次启动不会导入或移动 Zed 的配置、数据库和扩展。项目中的 `.zed/` 仍由两款编辑器共用。

| 平台 | 用户配置 | 数据与扩展 |
| --- | --- | --- |
| macOS | `~/.config/luma` | `~/Library/Application Support/Luma` |
| Windows | `%APPDATA%\Luma` | `%LOCALAPPDATA%\Luma` |
| Linux 和 FreeBSD | `$XDG_CONFIG_HOME/luma`，通常为 `~/.config/luma` | `$XDG_DATA_HOME/luma`，通常为 `~/.local/share/luma` |

要复用已有的 Luma 专用目录，先退出 Luma，再用 `--user-data-dir <目录>` 启动编辑器可执行文件。该目录下直接存放 `config/`、`db/` 和 `extensions/`。请勿指定 Zed 的数据目录。缓存和状态仍使用 Luma 的应用级路径。macOS 日志位于 `~/Library/Logs/Luma/Luma.log`，其他平台使用数据目录下的 `logs/Luma.log`。

## 更新与代理

官方稳定版启动时和之后每小时检查一次 [Luma 发行版](https://github.com/Refinex-Space/luma/releases)。下载后先校验安装包大小和 SHA-256，再安装并提示重启。关闭“自动更新”后，仍可手动检查。开发版和禁用自更新的包管理器版本会打开发行版页面。

打开“设置 → 网络 → 代理”。留空自动检测，手动设置可填入 `http://127.0.0.1:7890` 这样的代理地址。重启 Luma 后，更新、智能体和本地终端会使用此设置。可用 `NO_PROXY` 指定无需代理的地址。

维护者可在 `main` 上运行 [Luma Release](./.github/workflows/luma-release.yml)，输入带 `v` 前缀的 Cargo 版本号。发布作业使用 GitHub 自带令牌的 `contents: write` 权限，无需商店账号或个人令牌。macOS 包使用临时签名，未经 Apple 公证。Windows 安装包未签名。两种系统均可能拦截首次运行。

## 编译与打包

只编译编辑器时，按需选择 dev 或 release 构建。

```sh
cargo build --locked -p zed --bin zed
cargo build --locked --release -p zed --bin zed
```

使用 Cargo 默认输出目录和宿主架构时，产物为 `target/debug/zed` 和 `target/release/zed`，Windows 文件名带 `.exe`。指定 `--target` 后，输出路径会多一层目标三元组。桌面应用包和安装包还包含 CLI 等平台资源。

以下脚本生成 **Luma 开发包**。脚本使用[打包专用的 Cargo 配置](./.cargo/bundle-config.toml)，生成第三方许可声明，并可能下载构建工具或随包分发的组件。继承的[打包工作流](./.github/workflows/run_bundling.yml)记录了构建目标和产物路径。

### macOS 应用与 DMG

使用 Xcode 26 或更新版本、macOS SDK 26 或更新版本、CMake，以及带 `npm` 的 Node.js。[`script/bundle-mac`](./script/bundle-mac) 会按需安装上游维护的 `cargo-bundle` 分支，并在镜像中附上 GPL 许可证。在仓库根目录按需选择架构。

```bash
env -u SENTRY_AUTH_TOKEN ./script/bundle-mac aarch64-apple-darwin
env -u SENTRY_AUTH_TOKEN ./script/bundle-mac x86_64-apple-darwin
```

按当前的 `dev` 渠道配置，应用暂存于 `target/<target-triple>/release/dmg/Luma Dev.app`，应用标识符为 `com.refinex.luma-Dev`。镜像分别为 `target/aarch64-apple-darwin/release/Luma-aarch64.dmg` 和 `target/x86_64-apple-darwin/release/Luma-x86_64.dmg`。脚本每次只构建一种架构。执行 `-d` 构建后，脚本最后一步仍从 `release/` 读取远程服务端文件。本地调试可使用前面的 Cargo dev 命令。

本地构建默认使用临时签名。正式分发需要配置 Luma 自己的签名证书、描述文件和公证凭据。

### Windows 安装包

安装包脚本需要 PowerShell 7、安装在脚本指定路径的 **Visual Studio 2022 Community**、提供 `MakeAppx.exe` 的 Windows SDK **10.0.26100.0**，以及安装在默认路径的 **Inno Setup 6**。构建 ARM64 时还需安装该架构的 MSVC 工具和库。脚本会构建用于资源管理器右键菜单的辅助 AppX，以及 Inno Setup 安装程序。

在单独的本地 PowerShell 会话中设置临时 `GITHUB_ENV` 文件。[`script/bundle-windows.ps1`](./script/bundle-windows.ps1) 在 GitHub Actions 之外也会向该文件写入安装包路径。按需选择一种架构。

```powershell
$env:GITHUB_ENV = (New-TemporaryFile).FullName
.\script\bundle-windows.ps1 -Architecture x86_64
.\script\bundle-windows.ps1 -Architecture aarch64
```

Cargo 构建产物为 `target/<target-triple>/release/zed.exe`。本地安装包为 `target/Luma-x86_64.exe` 或 `target/Luma-aarch64.exe`，安装后使用 `Luma.exe`。正式签名前需核对 Appx 发布者与证书。

### Linux 归档包

按前文安装系统依赖。打包使用 Clang、LLD 12 或更新版本、`llvm-objcopy` 等 LLVM 工具、`envsubst`，以及构建远程服务端的 musl 工具链。如果 Clang 找不到 `ld.lld` 的绝对路径，将 `LLD` 设为已安装的链接器路径。继承的 Linux 打包流程还会准备 WASI SDK。

```bash
./script/download-wasi-sdk
./script/bundle-linux --skip-sentry
```

在对应架构的原生主机上，桌面归档包分别为 `target/release/luma-linux-x86_64.tar.gz` 和 `target/release/luma-linux-aarch64.tar.gz`。归档中含 CLI `bin/luma` 和编辑器 `libexec/luma-editor`。glibc、显卡驱动和桌面运行库由目标系统提供。仓库还保留上游的 [Flatpak](./script/flatpak/bundle-flatpak) 和 [Snap](./script/snap-build) 打包脚本。

## 项目结构

| 路径 | 职责 |
| --- | --- |
| [`crates/zed`](./crates/zed)、[`crates/cli`](./crates/cli)、[`assets`](./assets) | 桌面应用入口、命令行启动器和共享应用资源。 |
| [`crates/workspace`](./crates/workspace)、[`crates/project`](./crates/project)、[`crates/worktree`](./crates/worktree) | 窗口与面板状态、项目服务和项目文件树。 |
| [`crates/editor`](./crates/editor)、[`crates/project_panel`](./crates/project_panel)、[`crates/file_finder`](./crates/file_finder) | 编辑界面、项目树和文件搜索。 |
| [`crates/git`](./crates/git)、[`crates/git_ui`](./crates/git_ui)、[`crates/git_ui_core`](./crates/git_ui_core) | Git 操作、变更审查界面和关联 Worktree 管理。 |
| [`crates/terminal`](./crates/terminal)、[`crates/terminal_view`](./crates/terminal_view)、[`crates/agent_ui`](./crates/agent_ui) | 终端后端与界面，以及智能体和终端线程。 |
| [`crates/language`](./crates/language)、[`crates/lsp`](./crates/lsp)、[`crates/extension_host`](./crates/extension_host) | 语言基础设施、语言服务器通信和 WebAssembly 扩展运行时。 |
| [`crates/ui`](./crates/ui)、[`Cargo.toml`](./Cargo.toml) | 共享 UI 组件和工作区固定的 GPUI 依赖。 |
| [`script`](./script)、[`.github/workflows`](./.github/workflows) | 构建、Lint、打包脚本和继承的 CI 配置。 |

## 贡献前的检查

先检查改动涉及的 crate。以下示例检查 Git 代码，并运行 Git 界面 crate 的 GPUI 测试。

```sh
cargo fmt --check -p git -p git_ui
cargo check --locked -p git -p git_ui
cargo test --locked -p git -p git_ui
```

macOS 或 Linux 上可运行 `./script/clippy -p git_ui`，PowerShell 中可运行 `.\script\clippy.ps1 -p git_ui`。继承的[测试工作流](./.github/workflows/run_tests.yml)按平台准备环境，用 `cargo fmt --all -- --check` 和 `cargo nextest run --workspace --no-fail-fast --no-tests=warn` 执行全仓检查。部分测试套件需要 PostgreSQL 等服务。工作流的编排任务仅对上游组织开放，部分任务依赖上游运行器。

## 后续方向

- **独立分发**。迁移应用名、图标、应用标识符、设置路径和发布基础设施。验证 Apple Silicon、Windows x86_64 和 Linux 构建后，再发布平台安装包。
- **Git 审查**。参考 JetBrains IDE 的 Git 工作流，改进分支管理、提交历史、Diff 和冲突解决之间的衔接。
- **智能体终端**。基于现有终端线程开发 Luma 的终端管理器，完善会话切换与恢复，理顺并行 CLI 任务的 Worktree 分配和生命周期。
- **编辑与导航**。改进项目浏览和预览体验。以 [Java 扩展和 JDTLS](./docs/src/languages/java.md) 为起点，完善 Java 代码导航。
- **工程维护**。精简次要功能，测量资源占用，控制同步上游改动和更新扩展的成本。

## 上游与许可证

Luma 基于 [Zed](https://github.com/zed-industries/zed) 独立演进。感谢 Zed Industries 和 Zed 社区贡献者提供编辑器、配套工具和上游源码。

编辑器采用 [GPL-3.0-or-later](./LICENSE-GPL)。标明 [Apache-2.0](./LICENSE-APACHE) 的组件以各自的清单为准，并保留上游版权声明。[主题](./assets/themes/LICENSES)、[图标](./assets/icons/LICENSES)等第三方资源附有各自的许可声明。打包时通过 [`cargo-about` 配置](./script/licenses/zed-licenses.toml)和[许可声明生成脚本](./script/generate-licenses)汇总资源声明和依赖许可证。

仓库保留 Zed 的扩展 API 和运行时。Zed 扩展目录、ACP 注册表、托管 AI、协作和远程开发服务各有服务接入条件。Luma 的服务兼容性和访问授权尚未验证。[上游产品条款](./legal/zed-product-terms.md) · [第三方条款](./legal/third-party-terms.md)
