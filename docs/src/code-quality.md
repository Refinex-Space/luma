# Local Code Quality

Open a trusted local **folder** and then a supported file. In a desktop build with the offline bundle, Luma starts SonarLint Core on demand. Analysis is enabled by default. It uses the current buffer, including unsaved edits. No Sonar account, server, cloud, Docker, AI model or separately installed language extension is required. Luma integrates SonarSource components independently and has no official SonarSource endorsement.

Use **Code Quality** in the bottom dock or search for **Code Quality: Toggle Focus**. A squiggle identifies the affected range. Hover to see the message and rule key. Compiler diagnostics and findings from independent linters stay separate.

- **Analyzed Files** counts files checked by this workspace. Files with zero findings count too. **Current File** restricts the view. Neither count indicates complete project coverage.
- Search by file, rule or message. Filter by severity, rule key or analyzer repository. Select an issue to see local rule information, impact, examples and any related positions. Enter or double-click to open the location. Space shows details, Escape returns to the list.
- **Analyze** offers the current file, open files, current file’s directory or workspace. The directory action uses the active file’s parent. For a module rooted there, it includes nested files. Scans are bounded. Cancel stops pending work and the engine. Previously completed results may remain. Use **Restart Analyzer** to discard results and recheck open files.
- When an analyzer supplies a fix, inspect the proposed edits in the panel or use **Show Code Actions** in the editor. Applying it modifies the buffer. Review before saving. One undo restores a multi-edit fix. If the file has changed, open it and reanalyze first. Only fixes confined to the analyzed file are offered.

## Discuss a finding in the Agent panel

Right-click an issue or open its details. **Add to Agent** appends the issue and affected code to your draft. **Explain with Agent** requests an explanation without edits. **Ask Agent to Fix** prepares a request for a minimal fix and focused test. The last two choices also appear in the editor's code actions. The panel’s sparkle button is a shortcut for adding context.

The reference comes from the selected issue even if another editor has focus. The draft contains a snapshot of the affected lines, a file reference, rule, message, severity, positions, and any relevant analysis limitation. Large ranges are restricted to the exact match or refused. Reanalyze if the file has changed. Existing draft text stays in place.

Review the code and remove sensitive details before sending. None of these buttons sends a message. Submitting the draft uses your configured agent and its data policy. This feature requires an editable conversation with AI enabled for the file. Terminal sessions do not accept these drafts. Deterministic **Apply Quick Fix** works without AI.

## Settings

Go to **Settings → Languages & Tools → Code Quality**. Complex maps and lists open in the settings JSON editor. Set `enabled` to `false` to clear this source and stop its processes. Turning off `automatic` keeps manual commands available. A user-level disable takes precedence over project settings. Use the standard project settings file to share overrides with a team. Remove a key or use the normal settings reset to restore its inherited value.

This example enables an optional Python rule, changes its parameter, excludes generated files and disables JSX checks.

```json
{
  "code_quality": {
    "enabled": true,
    "automatic": true,
    "languages": { "jsx": false },
    "exclude": ["**/generated/**", "**/*.min.js"],
    "rules": {
      "python:S139": {
        "enabled": true,
        "parameters": { "legalTrailingCommentPattern": "^#\\\\s*noqa" }
      }
    },
    "minimum_severity": "INFO",
    "debounce_ms": 750,
    "max_file_kb": 1024,
    "max_files": 500,
    "heap_mb": 1024,
    "log_level": "warn"
  }
}
```

- Language keys are lowercase file extensions. Exclusions are worktree-relative globs. Invalid patterns fail closed. The analyzer’s standalone defaults apply unless overridden. Use **Disable Rule for User** in details and **Filter → Enable Rule for User** to reverse it. A more specific project rule can override this user preference.
- The severity threshold accepts `INFO`, `MINOR`, `MAJOR`, `CRITICAL` and `BLOCKER`. The list also supports temporary filters. The settings threshold affects editor diagnostics.
- Delay is clamped to 100–10,000 ms, file size to 1–8,192 KiB, the user scan limit to 1–5,000 files and JVM heap to 384–4,096 MiB. The heap limit excludes native and Node memory. Use `debug` to log timings. There is no workspace setting for executable paths.
- Generated outputs, ignored or private files, paths outside visible project directories and files without a project entry are skipped. Common excluded directories include `node_modules`, `target`, `dist`, `.gradle`, `.venv` and `vendor`. Shared and remote projects pause local analysis. Open the containing folder for a standalone file.

## Java and other languages

The default bundle handles Java, JavaScript, TypeScript, CSS, Python, Kotlin, Go, PHP and XML. Optional evaluation builds also cover HTML and selected infrastructure templates. See the [tested language matrix](./development/code-quality.md#matrix). Local checks do not include server quality gates, connected profiles or a complete CI scan.

Open the root containing your aggregator POM or Gradle settings. Luma
uses existing class files and reads Maven dependencies from the local
repository. It can also read literal Gradle dependencies from the Gradle
cache. Code Quality never runs build scripts or downloads missing artifacts.

If you see **Degraded**, open the finding for the missing context. For
`matching JDK 8`, install a project JDK 8 or [map an existing one](./languages/java.md).
For missing dependencies or compiled classes, prepare dependencies and
compile the affected modules with your trusted build tools, then reanalyze.
Maven defaults to `~/.m2/repository`. Set `MAVEN_REPO_LOCAL` in Luma's
launch environment for another repository. Gradle uses `GRADLE_USER_HOME`
or `~/.gradle`. Unresolved context can hide type-dependent findings.

## Troubleshooting

If you see no findings, check workspace trust, file type, scan coverage, active filters, size limit, exclusions and the rule key. A parse failure is distinct from a clean result. A damaged or missing analyzer stops checks without blocking editing. Repair by reinstalling a complete package. For source builds, follow the [bundle guide](./development/code-quality-bundle.md) and then restart the analyzer. There is no silent runtime download.

## 本地代码质量 {#zh}

打开受信任的本地项目目录，再打开受支持的文件。完整安装包默认按需启动分析，无需登录、联网或另装 Java 和 Node。Luma 独立集成 SonarSource 组件，未获得官方认证。单文件窗口请先打开所属目录。受限、共享和远程项目暂停检查。

从底部停靠栏打开 **Code Quality**，或在命令面板搜索 **Code Quality: Toggle Focus**。选择问题可读本地规则说明、示例、影响和关联位置，回车或双击跳转。支持搜索，并按严重程度、规则和分析器来源过滤。**Analyzed Files** 只统计本工作区已分析的文件。**Current File** 只看当前文件。**Analyze** 可检查当前文件、打开的文件、当前文件所在目录、指定文件或模块目录、整个工作区，支持取消和重启。

有官方修复时可从详情预览修改，也可用编辑器代码操作。修复只作用于当前文件，一次撤销恢复同一修复的全部修改。文件有变化时请重新分析。不要把零命中理解为完整项目已通过 CI。

右键问题或打开详情，用 **Add to Agent** 添加代码和规则上下文，**Explain with Agent** 请求解释，**Ask Agent to Fix** 请求最小修复建议。后两项也可在编辑器代码操作中找到。即使焦点位于其他文件，引用仍来自该问题的代码快照。内容会追加到可编辑的 Agent 草稿，由用户检查后主动发送。提交时适用所选智能体的数据处理规则。终端会话不接收草稿。**Apply Quick Fix** 可在无 AI 的环境中独立使用。

在 **Settings → Languages & Tools → Code Quality** 关闭总开关会清除本来源诊断并停止进程。关闭自动检查后仍能手动扫描。上方 JSON 示例给出了文件后缀、排除模式、规则与参数、严重度、防抖、文件大小、扫描数量、堆内存和日志配置。项目设置可共享规则。用户级总开关关闭时项目不能重新启用。规则详情可按用户禁用，过滤菜单可重新开启。删除覆盖项恢复继承值。

Java 多模块工程请打开包含聚合 POM 或 Gradle 设置的根目录。JDT LS 使用独立的 JDK 25，Sonar 使用内置 Java 21，业务项目可以继续使用 Java 8。若出现 `matching JDK 8`，请检查已安装的 JDK 8 或在[用户设置中登记路径](./languages/java.md)。无需切换全局 `JAVA_HOME`。

代码质量检查只读取已有的项目描述、依赖和编译产物。Maven 默认仓库为 `~/.m2/repository`，可通过启动 Luma 时的 `MAVEN_REPO_LOCAL` 指定其他位置。出现 **Degraded** 表示部分类型相关问题可能漏检。请用项目可信的构建工具准备依赖、编译所需模块后重新分析。组件缺失或损坏时请重新安装完整包，源码开发参见[离线组件构建说明](./development/code-quality-bundle.md#zh)。
