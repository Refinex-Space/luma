# Code Quality internals

This document covers the offline analysis engine and Java project support. See the [user guide](../code-quality.md) and [offline bundle guide](./code-quality-bundle.md) for operation and upgrades.

## Engine choice

Luma's desktop entry point initializes the native diagnostics crate. It registers a workspace service, an issue panel and an additional editor code-action provider. Existing language servers continue to own their own server IDs. No extension, account, SonarQube Server, MCP server or model is needed to analyze a buffer.

| Considered path                              | Decision                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| -------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Community extension                          | The [community wrapper](https://github.com/tskorupka/sonarqube-zed-extension/blob/7812072/wrapper/sonarlint-wrapper.js) demonstrates reverse requests. Its Node bootstrap, VSIX discovery and connected-mode handling would add another deployment and configuration path.                                                                                                                                                                                                                                                                                                                                                                                                       |
| Official language server with a Rust adapter | The [3.12 server](https://github.com/SonarSource/sonarlint-language-server/tree/3.12.0.75621/src/main/java/org/sonarsource/sonarlint/ls) negotiates full document changes, code actions and workspace folders. It uses additional client requests for ignored files, enumeration, exclusions, Java configuration, credentials and notifications. The client must handle configuration, initialization options, open/change/close, shutdown and exit. Its DiagnosticPublisher does not supply the document version in its published diagnostics and typically maps issues to warnings. Luma needs exact snapshot association, original issue metadata and no connection features. |
| Embedded server or JVM in the editor         | Server project administration, persistent indexes, quality gates, connected profiles and remote findings fall outside the local editor workflow. Loading analyzers inside the UI process would complicate failure recovery.                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Official Core in a companion process         | Selected. Use the unmodified LS JAR as a distribution of Core and dependencies. Instantiate the [analysis engine](https://github.com/SonarSource/sonarlint-core/tree/10.7.1.79146/backend/analysis-engine) directly. This avoids starting the LS backend, telemetry service and authentication listener. The bridge depends on version-specific Java APIs, so upgrade and retest them as a unit.                                                                                                                                                                                                                                                                                 |

The VS Code [4.12.0 dependency list](https://github.com/SonarSource/sonarlint-vscode/blob/4.12.0%2B76892/scripts/dependencies.json) supplies the original compatible set. The [6.5.0 manifest](https://github.com/SonarSource/sonarlint-vscode/blob/6.5.0%2B91377/package.json) includes LS 6.5.0.80029, Java 9.0, JS 14.6 and Python 5.33. Those versions are not interchangeable with the tested set. [SonarJava’s license notice](https://github.com/SonarSource/sonar-java#license) describes a change after November 29, 2024. Check each artifact against its own terms and [SSAL](https://www.sonarsource.com/license/ssal/) before considering replacement. The earlier releases lack subsequent rule and security fixes. Process isolation alone grants no redistribution rights. Keep the license texts in the bundle and review the matching source, embedded dependencies, signing and security updates before publication.

## Request lifecycle

1. Only local, visible, trusted project directories are eligible. Check worktree settings, private/ignored/external entries, extension, path and file size. Manual discovery traverses a worktree snapshot on a background executor. Scan limits bound the queue. A worktree snapshot may omit unindexed paths.
2. The service cancels the previous delay per edited file. It favors interactive work over queued manual scans. Each workspace runs one request at a time. The process starts after an eligible request. Cargo builds alone do not prepare Java resources.
3. Before launch, verify the bundle version, analyzer pins and file hashes. Use the bundled executable paths, clear inherited environment variables and set a private temporary directory. The child process group or Windows job owns descendants. Heap and processor limits apply to the JVM. Node has separate resource use. A five-minute idle timer releases the runtime.
4. Rust sends one UTF-8 JSON object per line. Requests carry an ID, worktree root, absolute file path, full current text, Sonar language key, test flag, properties and rule overrides. The Java bridge loads the plugins once with PluginsLoader, reads RulesDefinitionExtractor metadata, uses the official default activations plus overrides and posts an AnalyzeCommand. One command covers one file. File-level scheduling is incremental. Each request supplies a full snapshot.
5. Responses carry the ID, issues, an optional error and a degraded-context reason. The bridge checks indexing, recognized language, failed files and analysis errors. Each issue includes the original rule key, name, severity, type, impact data, message, plain-text description, range, related locations and supported edits. It limits findings to 250 per file, related locations to 32 and description length to 6,000 Java characters. HTML is converted to inert text. No webview loads resources from a rule.
6. Reject malformed, oversized or mismatched replies. Transport failure or a 90-second request timeout gets one fresh-process retry. Cancel drops the work and kills the process tree. No automatic retries for invalid inputs. Document identity, version, path, trust and service generation guard publication. There is no second LSP document-version counter.
7. Publish through LspStore with a dedicated ID. BLOCKER maps to error, CRITICAL and MAJOR to warning, MINOR to information and INFO to hint. Remove only exact duplicates within this provider, including severity, associated edits and related information in the comparison. The native panel preserves the original level. The project diagnostics view can omit low severities. Invalidate local reports when inputs change. The last scan is in memory only.
8. Validate all fix ranges in UTF-16, file identity, capability, version, issue ID and edit overlap before mutating the buffer. Apply all edits in one undoable operation. Cross-file fixes are withheld because one request provides only one verified input snapshot. No synthetic edits are generated.

## Java inspection lifecycle {#java-inspection-lifecycle}

The Java view in Code Quality reads primary diagnostics for active local JDT LS instances from LspStore and the current per-file Sonar report. The inspection index updates one path per publication. It groups the five verified pairs below only when their original UTF-16 ranges are equal in the same file. Related information stays with the primary diagnostic. The editor uses the JDT diagnostic for an exact pair. The Sonar report and its actions stay accessible. Clearing either provider restores the other provider independently.

| JDT problem | Sonar rule | Finding           |
| ----------- | ---------- | ----------------- |
| 268435844   | java:S1128 | Unused import     |
| 570425421   | java:S1068 | Unused field      |
| 536870974   | java:S1172 | Unused parameter  |
| 536870973   | java:S1481 | Unused local      |
| 67108967    | java:S1874 | Deprecated method |

JDT can highlight a whole method signature while Sonar highlights its name. Similarly, a resource variable and its initializer can have separate positions. Keep these findings separate. The same applies to related null-dereference locations. Code actions use the selected server's own diagnostic, including its opaque data, tags and original locations. A previous open session cannot supply a fix for a new one. Versioned notifications must match the current synchronized document. JDT LS 1.62 also sends notifications without versions. Luma can associate these with the document on receipt but cannot reconstruct the server's analysis time.

Code Quality batches are explicit and use the file count and size limits. Ordinary edits replace the per-file debounce timer. Import cleanup is a separate opt-in preview over eligible open files. Luma resolves one document's edits before querying the next, validates the full batch before applying, and never executes a workspace command from this preview. Tests use GPUI's deterministic clock and an optional offline Spring fixture.

## Supported analysis {#matrix}

The tested bridge uses Core 10.7.1.79146 from LS 3.12.0.75621. All rows need the bundled Java runtime. The JavaScript analyzer runs a local Node bridge and uses loopback networking. A positive fixture proves the reported case only. A blank fix column means no quick fix was verified for that language.

| Files                               | Analyzer version             | Evidence and limits                                                                                                                                          | Verified fix            |
| ----------------------------------- | ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------- |
| .java                               | Java and Java SE 8.5.0.37199 | S1764 and S1874. See project model below.                                                                                                                    |                         |
| .js, .jsx, .mjs, .cjs               | SonarJS 10.16.0.27621        | JS S1764. JSX and module variants routed without individual fixtures.                                                                                        |                         |
| .ts, .tsx, .mts, .cts               | SonarJS 10.16.0.27621        | Unsaved TS S6679. Incomplete types reported. TSX and module variants not separately tested.                                                                  | S6679 returned          |
| .css                                | SonarJS 10.16.0.27621        | S4647                                                                                                                                                        |                         |
| .py, .pyi                           | Python 4.23.0.17664          | S139 with a local override, S1764 by default. Stubs not independently verified.                                                                              | S139 applied and undone |
| .kt, .kts                           | Kotlin 2.20.0.4382           | S1764. Kotlin added separately, no project import or script evaluation.                                                                                      |                         |
| .go                                 | Go 1.17.1.145                | S1764. No go build.                                                                                                                                          |                         |
| .php                                | PHP 3.38.0.12239             | S1764, S1780                                                                                                                                                 |                         |
| .xml                                | XML 2.11.0.5671              | S1135                                                                                                                                                        |                         |
| .html, .htm                         | HTML 3.16.0.5274             | Evaluation only. S5254. Source and binary license declarations differ.                                                                                       |                         |
| Dockerfile, .tf, .yaml, .yml, .json | IaC 1.37.0.12742             | Evaluation only. Docker S6596, Terraform S1135, Kubernetes S6864 and CloudFormation S6295. No general JSON or YAML linting. License conflict pending review. |                         |
| Text                                | Text 2.16.0.4008             | Optional artifact only. Complete matching sources still under review. Secret scanning disabled.                                                              |                         |

C-family and OmniSharp packages requiring credentials are excluded. No claims are made for the complete SonarQube Server language catalog.

## Java project model

The [IntelliJ configurator](https://github.com/SonarSource/sonarlint-intellij/blob/bc5d71f/src/main/java/org/sonarlint/intellij/java/JavaAnalysisConfigurator.java) can query platform modules, SDKs, order entries and compiler settings. [VS Code’s client](https://github.com/SonarSource/sonarlint-vscode/blob/6.5.0%2B91377/src/java/java.ts) consults the Java extension. Luma keeps its [live JDT LS import](../languages/java.md#java-project-import) separate from the offline bridge. The bridge reads local descriptors and existing class files without invoking a project build. It never substitutes cached Maven or Gradle guesses for the active language server’s classpath.

For trusted local Java requests, the host supplies validated JDK homes and
local repository roots. Only the selected platform is passed to SonarJava
as `sonar.java.jdkHome`. The Java 21 engine keeps its isolated environment.
The separate JDT LS process uses JDK 25 and receives project runtimes
through `java.configuration.runtimes`. See [Java settings](../languages/java.md).

The bridge selects the nearest module. For Maven it follows local and
cached parent POMs, properties, compiler levels, imported BOMs and nested
reactor modules. It resolves compile and test paths separately, including
transitive dependencies, exclusions and sibling outputs. Cache artifacts
are read as analysis data. The bridge never puts them on its own JVM launch
classpath. It rejects linked paths, unsafe coordinates, external entities
and oversized or cyclic inputs. A new request reads current outputs.

Gradle support covers literal compiler levels, project references and
fixed versions in the local dependency cache. Gradle scripts are never
evaluated, so transitive or dynamic classpaths can remain incomplete.
Eclipse preferences and local `.classpath` entries are also supported.
Active Maven profiles, custom plugins, generated sources, nonstandard
output layouts and stale classes may require separate build validation.
A successful scan does not guarantee that every type was resolved.

The [Spring multi-module sample](https://github.com/spring-guides/gs-multi-module/tree/ef45093909f4997d25c7a25ce0300745cef7b8c0/complete)
provides a Java 8 test for cross-module and JUnit types. After compiling
the sample with its dependencies available locally, use absolute paths
for `LUMA_TEST_SPRING_ROOT` (the complete directory), `JAVA_8_HOME` and
`MAVEN_REPO_LOCAL`. The integration test checks both production and test
sources in both directions, including the four expected S5786 locations.
The offline engine suite can additionally check the Java 8 platform API
against the Java 21 fallback by setting `LUMA_TEST_JDK_8`.

## Agent interaction and upstream comparisons

[VS Code chat context](https://code.visualstudio.com/docs/chat/copilot-chat-context) and [Cursor prompting](https://cursor.com/docs/agent/prompting) support explicit context attachment. [JetBrains AI Assistant](https://www.jetbrains.com/help/ai-assistant/explain-code-with-ai.html) provides an explanation action. Sonar's own AI CodeFix for [VS Code](https://docs.sonarsource.com/sonarqube-for-vs-code/ai-capabilities/ai-codefix) and [IntelliJ](https://docs.sonarsource.com/sonarqube-for-intellij/ai-capabilities/ai-codefix) requires connected infrastructure. No Sonar AI service is invoked by Luma.

The application supplies a draft handler to diagnostics. It resolves the issue’s own file, checks the analysis stamp and content digest, and captures the affected lines. The Agent panel appends a native selection mention and a visible summary to an editable conversation. A loading conversation can queue context. Terminal sessions do not accept diagnostic drafts. The user controls submission and provider choice. This is separate from applying an official analyzer edit. Source comparisons do not establish matching counts, speed or rule behavior in running third-party IDEs.

## Validation

On macOS ARM64, a development build with a clean profile and synthetic project ran under a local sandbox that denied external network connections and allowed loopback. The engine suite completed 36 evaluation requests under the same restriction. A default-plugin run covered 32 requests including the expected unavailability of optional analyzers. The desktop test exercised a Python multi-edit fix, undo, the editor’s code actions and a Java/JS/Python workspace scan. No personal account was used.

The sandboxed run took 1,787 ms for the first Python request including process initialization, 56–68 ms for the next three Python requests and 5,088 ms for the first TS request. These are sample observations on a development machine. The separate Rust process-recovery test, including two verified launches, took 32.15 seconds with the original unoptimized hash path and 3.94 seconds with ring. The idle JVM and Node processes after the three-file scan each used about 310 MiB RSS. Enabling analysis adds no JVM when there is no supported file. These measurements do not cover enterprise codebases, process-tree peaks, release startup overhead or other operating systems.

Run the [bundle tests](./code-quality-bundle.md), then the following commands from the repository root.

```sh
cargo test --locked -p diagnostics -p settings_content -p settings_ui --lib
LUMA_TEST_QUALITY_BUNDLE="$PWD/target/debug/code-quality" cargo test --locked -p diagnostics --lib code_quality_real_engine -- --ignored
LUMA_TEST_QUALITY_BUNDLE="$PWD/target/debug/code-quality" cargo test --locked -p diagnostics --lib code_quality_real_java8_spring_modules -- --ignored
python3 tooling/code_quality/test_maven.py
python3 tooling/code_quality/test_packaging.py
cargo test --locked -p agent_ui --lib quality_context
cargo build --locked -p zed --bin zed
```

The bundle script validates downloads and the installed file inventory. The application verifies pinned JARs and manifest digests. A manifest does not authenticate itself. Protect the installation with platform signing and permissions. Runtime network isolation was an acceptance test on macOS. Production builds do not impose a system firewall. Neither a packet audit nor a complete third-party legal audit has been performed.
