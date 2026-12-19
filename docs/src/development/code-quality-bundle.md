# Build the local code quality bundle

Prepare all analyzers and runtimes on the build machine. A packaged editor
can then start the analyzer without downloading dependencies or consulting a
project's build tools.

## Prepare a development build {#prepare}

From the repository root, use Python 3.8 or newer, curl and a JDK with
`javac --release 17`. The first command downloads the pinned dependencies.
On Windows, use `python` in place of `python3`.

```sh
python3 script/prepare-code-quality --output target/debug/code-quality
python3 tooling/code_quality/test_engine.py target/debug/code-quality
```

The second command runs real analysis requests against synthetic files.
It also compiles a synthetic Java dependency. Use the same output folder
as the editor binary if you use a custom Cargo target folder.

To run the Java language server with the same JDK as packaged builds,
prepare its separate directory next to the editor binary.

```sh
python3 script/prepare-code-quality --jdtls-jdk --output target/debug/jdtls-jdk
python3 script/prepare-code-quality --jdtls-jdk --verify-only --output target/debug/jdtls-jdk
```

The build cache is `target/code-quality-cache`. To rebuild without network
access, use the following command after populating the cache.

```sh
python3 script/prepare-code-quality --offline --output target/debug/code-quality
```

A missing or corrupt cache entry stops an offline build. Check its published
digest and provenance before replacing it. Build output goes into a temporary
folder first. Keep unrelated files out of the output folder.

## Package the editor {#package}

The platform bundle scripts run the preparation step by default. Both x86-64
and ARM64 have pins for each platform. Select an explicit Rust target triple
from `tooling/code_quality/runtimes.json` with `--target` for cross-packaging.

| Script                      | Location inside the installation             |
| --------------------------- | -------------------------------------------- |
| `script/bundle-mac`         | `Contents/Resources/code-quality`            |
| `script/bundle-linux`       | `libexec/code-quality`, beside `luma-editor` |
| `script/bundle-windows.ps1` | `code-quality`, beside `Luma.exe`            |

The bundle scripts place `jdtls-jdk` alongside `code-quality`. JDT LS
uses JDK 25.0.5.1 from the pins in `tooling/code_quality/jdtls-runtimes.json`.
Windows ARM64 uses Zulu. The other targets use Temurin. The JDK has a
separate manifest, license files and checksum verification. Update both
directories on upgrades.

The analyzer includes Eclipse Temurin 21 and Node.js 22. Windows ARM64
uses Temurin 21.0.12.1+1. The other targets use 21.0.13.1+2. Review
patch availability for each target before release. The Java bridge targets
Java 17 bytecode. The JDK used by the project under analysis is independent
of these runtimes. Use `--local-runtime` only for standalone bridge
development. It omits Java and Node and produces an incomplete editor bundle.

Each bundle includes `manifest.json` version 1. Its `files` object maps
relative paths with forward slashes to lowercase SHA-256 values for every
regular file except the manifest itself. `licenses/inventory.json` records the
input artifacts for this build. The Rust host also checks the Maven artifacts
against the compiled-in pins. Protect the entire installation, including the
manifest, through platform signing and filesystem permissions. The manifest
alone cannot authenticate the publisher. The macOS packaging step runs
`--verify-only` after signing to detect any changes to the bundled files.

## Upgrade or replace components {#upgrade}

1. Compare the [upstream version set](https://github.com/SonarSource/sonarlint-vscode/blob/4.12.0%2B76892/scripts/dependencies.json) with `tooling/code_quality/components.json`.
   Check the Core version inside the language server JAR. Update Java and its
   symbolic execution plugin together. Evaluate Kotlin separately.
2. Check licenses at the matching source revisions, Maven POMs and JAR
   manifests. Verify upstream signatures against independently authenticated
   keys. Review embedded dependencies and security fixes. Record the
   artifact coordinates and SHA-256 values. Check the
   [Temurin releases](https://github.com/adoptium/temurin21-binaries/releases)
   and [Node.js checksums](https://nodejs.org/dist/v22.24.0/SHASUMS256.txt)
   when updating the runtime pins.
3. Update `tooling/code_quality/NOTICE.txt`, including copyright and source
   links. Preserve bundled licenses and third-party notices. Prepare the
   complete matching source and build materials for distribution with the
   binaries. A Maven sources JAR can omit embedded code. Review
   [LGPL v3 section 4](https://www.gnu.org/licenses/lgpl-3.0.html#section4)
   and [GPL v3 section 6](https://www.gnu.org/licenses/gpl-3.0.html#section6)
   for replacement, debugging and source delivery requirements.
4. Rebuild the bundle and editor together. Run the engine tests and verify
   cold startup without network access, native execution, package signatures,
   update and rollback on each architecture. Keep the previous complete
   editor and matching bundle together for rollback.

The default package excludes three artifacts marked `optional`.
HTML 3.16.0.5274 has differing source and binary license declarations.
IaC 1.37.0.12742 lacks an explicit license in its POM and uses a vendor name
in its JAR. The complete build source for Text 2.16.0.4008 is unconfirmed.
For local evaluation only, add `--include-experimental`. This stages all
three artifacts. Staging Text does not enable secret scanning. Keep these
bundles out of distribution until review is complete.

## 离线打包与升级 {#zh}

在仓库根目录使用 Python 3.8+、curl 和 JDK 17+ 执行上面的开发构建命令。
首次构建下载锁定制品，后续可加 `--offline` 仅使用已校验缓存。
macOS、Linux、Windows 的打包脚本分别生成分析器的 `code-quality` 和 JDT LS 的
`jdtls-jdk`。后者独立提供 JDK 25，支持单独构建和校验。
交叉打包只检查包的内容，各平台仍需实机验证启动、签名、更新和回滚。

升级时一起核对语言服务器内的 Core、分析器及运行时版本，检查来源、签名、
安全修复和许可。更新清单、版权声明和对应源码链接，准备完整源码及构建材料，
再一起重建编辑器和分析包。回滚时使用同一版本的整套安装包。

HTML、IaC 和 Text 的许可或源码仍待核实，仅用
`--include-experimental` 在本地准备验证包。该开关不会启用秘密扫描。
公开分发前请复核 `tooling/code_quality/NOTICE.txt` 中列出的差异。

## Related build guides {#related}

- [macOS](./macos.md)
- [Linux](./linux.md)
- [Windows](./windows.md)
