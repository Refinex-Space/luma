# Browser internals

## Build and runtime {#build}

```sh
cargo build --locked -p zed --bin zed
node script/install-browser.mjs
```

The installer needs Node.js 22.1+, curl and unzip (tar.exe on Windows). It stages an official Electron 45.7.0 archive, checks a platform-specific SHA-256 from the matching Electron npm package, verifies the extracted version and notices, then renames the staged directory. Use `--archive /absolute/path/to/archive.zip` to supply an offline archive. It does not overwrite a populated installation. Keep runtime and user data directories private and outside untrusted workspaces.

| System  | Runtime under the Luma data directory                 |
| ------- | ----------------------------------------------------- |
| macOS   | `browser/45.7.0/Electron.app/Contents/MacOS/Electron` |
| Windows | `browser/45.7.0/electron.exe`                         |
| Linux   | `browser/45.7.0/electron`                             |

The installer has x64 and arm64 hashes for each system. An absolute `LUMA_BROWSER_RUNTIME` overrides the version directory for development. Without an override, the launcher checks the selected data directory first and falls back to the default Luma installation when the executable is absent. A mismatched version fails closed. Never source this from a web page or project settings. Linux requires working Chromium sandbox support and system libraries. Keep the sandbox enabled. The regular Luma desktop package stays independent. Official signed and notarized bundles, Windows pipe handling, Linux sandbox deployment and FreeBSD support have not been validated. Stock macOS helper binaries tested here were ad hoc signed. A matching checksum alone cannot authenticate a publisher.

## Runtime boundary {#boundary}

The `browser_ui` crate registers workspace actions, a native Item and a session per workspace. Browser tabs own the session helper through reference counting. The executable embeds three JavaScript files from `tooling/browser` at build time. On first use, it writes them to a private temporary directory and launches a separate process there. The helper uses a nonpersistent Chromium partition for the workspace. A `luma_resources_v1` request with `action=browser.open` gets a fresh session and helper, protecting existing cookies and storage. The first navigation is restricted to the authorized loopback origin, including redirects. The workspace and owning root conversation must still match when the page finishes loading. A pending preview cannot replace a manual grant. No editor page is hosted in Electron.

The macOS GPUI implementation at revision `7272919` registers its own NSApplication subclass. The [cef-rs sample](https://github.com/tauri-apps/cef-rs/tree/6c4b3df/examples/cefsimple) also owns application event dispatch and has platform-specific sandbox bootstrap requirements. An in-process CEF integration would require coordination with GPUI. This assessment was based on source review. No CEF benchmark was run. [VS Code's native view model](https://github.com/microsoft/vscode/tree/b282b1a/src/vs/platform/browserView) illustrates overlay and focus issues with native child views.

The helper uses [Chromium offscreen rendering](https://www.electronjs.org/docs/latest/tutorial/offscreen-rendering). JSON lines carry commands and events over inherited pipes. A frame header precedes exactly width × height × 4 BGRA bytes. The reader checks size before allocation. The foreground places the image in GPUI's render pass and releases the replaced texture. Each tab allows a single frame in flight, acknowledges it on paint and requests a redraw if content changed meanwhile. The current cap is 30 fps and 16 megapixels. Copies through CPU memory and the GPU atlas remain a cost. This path does not share GPU textures. The helper uses the Chromium DevTools shipped with its runtime and a per-page [debugger](https://www.electronjs.org/docs/latest/api/debugger) for CDP. No remote debugging port is needed.

## Security and maintenance {#security}

- Page renderers use the [Chromium sandbox](https://www.electronjs.org/docs/latest/tutorial/sandbox), context isolation and web security. They receive no Node API, preload bridge or direct IPC handle. The helper main process is privileged. Treat it and its distribution as trusted computing components.
- Only an explicit grant binds a page to a project and conversation or an external connection. The helper checks origin, generation and action. Cross-origin main-frame redirects are blocked during a grant. This does not restrict normal page subresource requests or backend side effects. Permission review is still necessary.
- `inspect.cjs` keeps element handles in an isolated world, uses a bounded DOM traversal, caps AX and log output, and checks hit targets and document lifetime. Framework hints can be forged. Local navigation requires a unique, canonical, supported source file inside a visible trusted worktree. Full Source Map resolution is available within DevTools where the site provides maps. Luma's direct editor links use development hints or matching local paths.
- The CLI adapter uses stdio and an authenticated local socket or named pipe. A connection identifies a process, not an individual human. Tool clients receive no arbitrary CDP or JavaScript entry point. Review [MCP setup and its limitations](https://github.com/Refinex-Space/luma/blob/develop/tooling/browser/MCP.md).
- Temporary files are removed on normal shutdown. An OS crash or forced exit may leave temporary data. Saved Agent drafts, clipboard contents, screenshots and downstream chat history have independent lifetimes. To update Chromium, review Electron security releases, update the version in the Rust launcher, helper and installer together, refresh verified platform hashes and rerun the tests before distribution. Updates are manual.

## Verification {#verification}

```sh
cargo test --locked -p browser_ui --lib
cargo test --locked -p ide_ai -p agent_ui --lib browser
node script/check-i18n.mjs
./script/check-keymaps
```

Set `LUMA_BROWSER_RUNTIME` to the absolute installed version directory and run the following command. Without that variable the real Chromium tests skip.

```sh
node --test tooling/browser/host.test.cjs tooling/browser/inspect.test.cjs tooling/browser/mcp.test.cjs
```

For a manual pass, use a disposable Luma data directory and local app. Check the [user workflow](../browser.md), split panes, high-DPI hit testing, DevTools console and network failures, annotations, temporary CSS, cancel and revoke, then check the helper exits after the last tab closes. Compare idle, scrolling and animated pages at the same viewport. The host test measures delivered frames over one second for a static, animated and hidden 360×300 page at scale 1. On a macOS arm64 development machine the observed counts were 0, 29–30 and 0. These counts do not measure input latency or full-resolution editor frame rate.

## Licensing and remaining work {#licenses}

The new Rust code uses Luma's GPL-3.0-or-later license. The separately installed Electron distribution has an MIT license and contains Chromium and other third-party components. Preserve its `LICENSE` and `LICENSES.chromium.html`, review the component-specific obligations before redistribution, and verify platform signing separately. The installer uses the unmodified vendor distribution. The new Node scripts use built-in modules only. VS Code (MIT) and cef-rs (MIT/Apache-2.0) were studied without copying their implementation. Interaction references include [Cursor Visual Editor](https://cursor.com/blog/browser-visual-editor) and [Codex browser comments](https://openai.com/index/codex-for-almost-everything/). No code or assets from those products are bundled.

Current limits include ephemeral profiles, no download manager or favicon cache, no permission prompts for device access, incomplete popup authentication, separate DevTools, one user-selected tab per grant and no automatic screenshot attachment. A page can display sensitive data outside detectable form controls. The current inspector handles the main document. Component hints depend on framework versions and build metadata. Mobile simulation changes layout, touch and pointer characteristics. It does not reproduce a physical device. Test IME composition, display changes, large or animated surfaces and platform packaging on target hardware before shipping.
