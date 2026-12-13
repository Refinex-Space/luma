---
title: Luma 桌面版发布手册
description: 从 develop 准备版本，在 main 触发 GitHub Releases，核对安装包和自动更新，处理发布失败。
---

# Luma 桌面版发布手册

发布一次稳定版需要两步。先把带有新版本号的代码合并到 `main`，再手动运行 [Luma Release](https://github.com/Refinex-Space/luma/actions/workflows/luma-release.yml)。**合并到 main 不会自动发版。** 工作流会自行创建标签、上传安装包并公开发布，无需提前打标签或建 Release 草稿。

以 `1.34.0` 升到 `1.34.1` 为例。执行前把示例版本替换为本次目标版本。所有命令均在仓库根目录运行。委托智能体发布时，可直接复制[任务模板](#agent)。

| 在哪里填写                                     | 示例值    | 用途                                  |
| ---------------------------------------------- | --------- | ------------------------------------- |
| `crates/zed/Cargo.toml` 的 `[package].version` | `1.34.1`  | 编译进桌面应用的版本号                |
| GitHub Actions 的分支                          | `main`    | 选择要构建的代码                      |
| 工作流输入框 `tag`                             | `v1.34.1` | 校验源码版本，指定将要创建的 Git 标签 |

## 1. 确定发布范围 {#scope}

在 [Releases](https://github.com/Refinex-Space/luma/releases) 查看 **Latest**。按主、次、补丁三个数字比较，选择比已发布稳定版更高的版本。工作流校验格式和重名，**不会阻止一个尚未用过的低版本成为 Latest**。客户端只安装比本机版本高的稳定版。

确认你有仓库写权限，Actions 已启用。发布作业使用 GitHub 内置令牌的 `contents: write` 权限，无需配置个人令牌。命令行操作需要已登录的 GitHub CLI（`gh`）。也可以用 GitHub 网页操作 PR、触发工作流和查看结果。

```sh
git status -sb
git remote get-url origin
git fetch --no-tags origin main develop
git status -sb
git log --oneline origin/develop..HEAD
git log --oneline origin/main..HEAD
git ls-remote --tags origin refs/tags/v1.34.1
```

- 确认当前分支是 `develop`，`origin` 指向 `Refinex-Space/luma`。若落后于远端、存在未提交改动或有不应发布的提交，先处理范围问题。
- 第一段提交列表将随推送进入 `develop`，第二段是本次合并涉及的提交。核对两者，尤其是其他人已推送的改动。
- 最后一条命令应成功且没有输出。另查 Releases 中是否有同名草稿，查看 Actions 是否已有本次发布在排队或运行。发现任一情况，先按[失败恢复](#recovery)核对。

## 2. 更新版本并验证 {#version}

在 [crates/zed/Cargo.toml](https://github.com/Refinex-Space/luma/blob/main/crates/zed/Cargo.toml) 的 `[package]` 下只改 `version = "1.34.1"`。桌面包的内部名称仍为 `zed`。同步根目录 `README.md` 和 `README.zh-CN.md` 中的源码版本。保留 `crates/zed/RELEASE_CHANNEL` 为 `dev`，工作流只在构建副本中切换到 `stable` 并启用自动更新。

用 Cargo 同步 `Cargo.lock`，再查看差异。下例适用于 macOS、Linux 和 Git Bash。在 PowerShell 中将 `/dev/null` 换成 `$null`。

```sh
cargo metadata --format-version 1 > /dev/null
git diff -- crates/zed/Cargo.toml Cargo.lock README.md README.zh-CN.md
git diff --check
```

单纯升版时，锁文件应只改 `name = "zed"` 对应的版本。若还有依赖变化，先查明原因。不要用全量 `cargo update` 处理升版。

```sh
cargo build --locked -p zed --bin zed
cargo test --locked -p auto_update -p release_channel --lib
python3 script/test-luma-release.py
cargo xtask check-workflows
```

使用项目指定的 Rust 工具链和 Python 3.11 或更高版本。Windows 可用 `py -3` 代替 `python3`。以上检查通过后，再核对本次功能改动的测试结果。若改了发布工作流，另用 `actionlint .github/workflows/luma-release.yml` 检查这个手写文件。

## 3. 提交并合并到 main {#merge}

功能改动已提交后，逐条执行下列命令。确认暂存区只有本次版本和文档改动，再提交和推送。

```sh
git add -- crates/zed/Cargo.toml Cargo.lock README.md README.zh-CN.md
git diff --cached
git commit -m "chore(release): 准备 Luma 1.34.1"
git push origin HEAD:refs/heads/develop
```

打开 [develop → main 的比较页](https://github.com/Refinex-Space/luma/compare/main...develop)。确认 base 为 `main`、compare 为 `develop`，复用已有 PR 或创建新 PR。按仓库规范填写变更说明、验证结果和末尾的 `Release Notes:`。核对提交、文件及必要检查后合并，保留 `develop` 分支。

记录合并后 GitHub 显示的提交 SHA。触发前再次核对远端分支和版本。

```sh
git fetch --no-tags origin main
git rev-parse origin/main
git show origin/main:crates/zed/Cargo.toml | head -n 10
```

PowerShell 可用 `Select-Object -First 10` 代替 `head -n 10`。如果 `main` 已有新提交，重新核对新增改动是否属于本次发布。**工作流在触发时锁定 main 的提交 SHA**。此后合并的改动留到下一次构建。

## 4. 触发一次发布 {#dispatch}

网页和命令行任选一种。提交后工作流会自动公开发布，成功前没有第二次确认。

### 从网页发布 {#web}

1. 打开 [Actions → Luma Release](https://github.com/Refinex-Space/luma/actions/workflows/luma-release.yml)，点击 **Run workflow**。
2. 分支选择 `main`，在 `Stable version matching crates/zed/Cargo.toml` 输入框填写 `v1.34.1`。
3. 核对分支和版本，点击 **Run workflow**，打开新任务并保存链接。

找不到按钮时，核对写权限、默认分支上的工作流文件和 [GitHub 手动触发说明](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/manually-run-a-workflow)。

### 从命令行发布 {#cli}

仅在尚未触发时执行第一条命令。第二条命令用于找回运行记录。

```sh
gh workflow run luma-release.yml -R Refinex-Space/luma --ref main -f tag=v1.34.1
gh run list -R Refinex-Space/luma -w luma-release.yml -b main -L 5 --json databaseId,headSha,createdAt,status,conclusion,url
```

核对返回的链接、触发时间和 `headSha`。将下文的 `RUN_ID` 替换为链接中 `/runs/` 后面的数字，也就是 `databaseId`。

```sh
gh run watch RUN_ID -R Refinex-Space/luma --interval 60 --exit-status
gh run view RUN_ID -R Refinex-Space/luma --json headSha,status,conclusion,url
```

[工作流](https://github.com/Refinex-Space/luma/blob/main/.github/workflows/luma-release.yml) 依次执行版本预检、六个并行构建和发布。全部构建通过后，[发布脚本](https://github.com/Refinex-Space/luma/blob/main/script/luma-release) 创建草稿，上传并校验附件，创建指向构建提交的标签，最后公开 Release 并设为 Latest。用户从 Releases 页面下载正式包。Actions 中的临时产物只保留 7 天。

## 5. 验收发布和自动更新 {#verify}

```sh
git ls-remote --tags origin refs/tags/v1.34.1
gh release view v1.34.1 -R Refinex-Space/luma --json tagName,targetCommitish,isDraft,isPrerelease,url
gh api repos/Refinex-Space/luma/releases/latest --jq '.tag_name, (.assets[] | [.name,.state,.size,.digest] | @tsv)'
```

- 运行结果为 `completed` 和 `success`，包括 `publish`。标签指向的 SHA、`targetCommitish` 和 `headSha` 均与批准的提交一致。
- Latest 为 `v1.34.1`，`isDraft` 和 `isPrerelease` 均为 `false`。应有下列六个安装包和一份 `SHA256SUMS`，共七个上传附件。GitHub 自动生成的源码归档不计入。
- 各附件状态为 `uploaded`、大小大于零、摘要以 `sha256:` 开头。核对清单中六个摘要与 API 一致，并实际下载至少一个平台的包验证。

| 平台    | Apple Silicon 或 ARM64      | Intel 或 AMD x86_64        |
| ------- | --------------------------- | -------------------------- |
| macOS   | `Luma-aarch64.dmg`          | `Luma-x86_64.dmg`          |
| Windows | `Luma-aarch64.exe`          | `Luma-x86_64.exe`          |
| Linux   | `luma-linux-aarch64.tar.gz` | `luma-linux-x86_64.tar.gz` |

例如，在 macOS 上下载 Apple Silicon 版到新的验证目录。将 `shasum` 输出与 `SHA256SUMS` 中同名文件的摘要逐字比较。

```sh
gh release download v1.34.1 -R Refinex-Space/luma -p SHA256SUMS -p Luma-aarch64.dmg -D target/verify-v1.34.1
shasum -a 256 target/verify-v1.34.1/Luma-aarch64.dmg
cat target/verify-v1.34.1/SHA256SUMS
hdiutil verify target/verify-v1.34.1/Luma-aarch64.dmg
```

Linux 可用 `sha256sum`，Windows 可用 `Get-FileHash -Algorithm SHA256`。目前 macOS 包采用临时签名，未经 Apple 公证，Windows 安装包未签名。系统可能阻止安装，摘要校验不能证明发布者身份。

用独立测试目录中的旧版官方稳定包执行“检查更新”。确认下载、安装、重启后，在“关于”核对新版本和提交。手动检查也会安装可用更新，避免拿日常工作副本试验。开发版只打开发行页。代理设置和自动检查频率见[更新说明](../update.md)。

## 失败恢复 {#recovery}

先打开失败的作业，或运行 `gh run view RUN_ID -R Refinex-Space/luma --log-failed`。分享错误时隐去凭据和临时下载链接。

| 看到的状态                           | 下一步                                                                                                                                               |
| ------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| 触发超时、排队或状态未知             | 先用 `gh run list` 找回这次运行。已有任务就继续跟踪，避免重复触发。                                                                                  |
| `validate` 跳过或版本不匹配          | 核对仓库、分支和该次提交的 Cargo 版本。分支必须为 `main`，标签带小写 `v`，不带预发布或构建后缀。                                                     |
| 构建失败，尚无草稿和标签             | 临时故障可在原运行中重跑失败作业。若修改了代码或工作流，重新走 PR，合并后从新提交触发。                                                              |
| `publish` 失败或已存在同名标签、草稿 | 先查公开 Release、草稿、标签和附件，记录对应 SHA。脚本会拒绝同名记录。不要盲目重跑、覆盖标签、删除草稿或公开不完整的包。由维护者核对后决定如何恢复。 |
| 已公开但验证失败                     | 先确认是否只剩 Latest 核验失败。若安装包确有问题，告知用户暂停自动更新，修复后发布更高的补丁版本。客户端不会自动降级。                               |

## 交给智能体执行 {#agent}

选择一个模板，把版本改成本次目标后发给智能体。发布授权仅限本次对话指定的操作。

**只做预检**

> 请按 `docs/src/development/luma-release.md` 预检 Refinex-Space/luma 的 v1.34.1。核对工作区、待发布提交、当前 Latest、版本号、已有标签、草稿和运行记录。只报告结果与风险，不修改文件或触发发布。

**授权完整发布**

> 请按 `docs/src/development/luma-release.md` 发布 Refinex-Space/luma 的 v1.34.1。先做预检。若有未确认的改动、提交不符、同名标签或草稿，停下说明。已有本次运行时继续跟踪，避免重复触发。
>
> 本次允许更新版本及相关文档，运行验证，仅提交本次改动并推送 develop。允许创建或复用 develop → main 的 PR 并合并，从核对过的 main 触发 Luma Release 创建标签并公开发布。保留 develop，不覆盖已有发布。
>
> 跟踪到发布结束，核对标签、Latest、七个附件和摘要。返回 PR、提交 SHA、工作流及 Release 链接，区分实测通过、失败与未验证的平台。
