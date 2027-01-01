---
title: Java
description: "Configure Java language support in Luma, including language servers, formatting, and debugging."
---

# Java

[Java 开发操作手册（中文）](./java-guide.zh-CN.md)按使用场景列出 20 项功能的入口、操作步骤和排查方法。

Press {#kb search::FindAction} to find an action by name in the current editor.
After [importing the project](#java-project-import), you can [run a main class](#run-a-java-application) directly from its source file.

Luma uses these components for Java.

- [Java language extension](https://github.com/zed-extensions/java)
- Tree-sitter: [tree-sitter/tree-sitter-java](https://github.com/tree-sitter/tree-sitter-java)
- Language Server: [eclipse-jdtls/eclipse.jdt.ls](https://github.com/eclipse-jdtls/eclipse.jdt.ls)

## Java project import {#java-project-import}

Open a trusted local folder and a Java file. With the Java extension installed,
Luma reads the projects that JDT LS imports. Open the top-level folder to
include sibling Maven or Gradle modules. For a folder without a build file,
Luma passes the opening file to JDT LS so it can infer the source root from
the package declaration.

The import records module dependencies, source and test roots, output
folders, libraries, compiler levels, and the VM selected for each module.
JDT LS may use a different module name from the folder name. A containing
folder alone does not establish a Maven parent or a compile dependency.

If you change a build file, allow JDT LS to reload the project according to
your build synchronization settings. Until it confirms the change, the last
import can be stale. If a change is missing, restart the Java language server
and check its import log. Luma does not run an extra build to read the model.

JDT LS groups some resource and source folders together. Luma distinguishes
reported attributes from folder conventions and leaves ambiguous roles
unknown. Source attachments are resolved on demand for JDT class locations.
Local Code Quality continues to use its separate offline analysis context.

## Java project context for agents {#java-agent-context}

Open a trusted, unshared local folder. Let JDT LS import the Java project. Import Maven in Luma for the effective model and dependency paths. Spring queries use the configured Spring Tools service. Running a query does not run Maven, start an application, apply an edit or connect to a database.

Run **Agent: Show Java Context** (`agent::ShowJavaContext`) on a saved Java symbol. Choose a query, set the scope and press Enter. Use the source and related links to check the origin. **Add to Agent draft** appends the selected record to an editable conversation without sending it. You can expand the JSON to review it. If you change the file, permissions or project, refresh the preview. The material you already added stays in your draft.

In a compatible chat, review the [IDE editor tools](../ai/native-runtimes.md#editor-tools) before sharing a selection. A separate Java MCP client can request `java_context` after you approve the connection, subject to [tool permissions](../ai/tool-permissions.md). Use the visible worktree name in `path`. For a symbol, supply its file and zero-based UTF-16 line and column. The editor displays one-based positions.

| Question                                                  | Operations and inputs                                                                                                           |
| --------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| Which modules and JDKs are in this project?               | `project`, `modules`, `sdk`                                                                                                     |
| Which modules depend on this one?                         | `module_dependencies` with the consumer in `module`, or `module_impact` with the changed module in `name`                       |
| Why is this artifact on the classpath?                    | `maven_model`, `dependency_tree`, `dependency_impact`. Use a coordinate such as `org.springframework:spring-web`                |
| Who uses or implements a symbol?                          | `symbols`, `references`, `implementations`, `call_hierarchy`, `type_hierarchy`                                                  |
| What should I check before editing?                       | `symbol_impact`, `refactoring_impact`. Apply changes only through the reviewed [refactoring preview](#java-refactoring-preview) |
| Which declarations may be unused?                         | `unused`, `diagnostics`. Use current JDT reports for open files. Check indirect uses and framework callbacks                    |
| Where is a bean defined or injected?                      | `beans`, `injections`, `bean_graph`. Supply the bean name or type. Compare candidates and selection reasons                     |
| Which controllers expose an endpoint?                     | `endpoints` with a controller, method or HTTP route                                                                             |
| Who reads this property?                                  | `configuration`, `property_usages` with the property key. Values are withheld                                                   |
| Which repositories and SQL statements refer to an entity? | `entity_impact` with an entity, repository or mapper file and a qualified name. Inspect the linked declarations locally         |

For example, ask for the dependency path in a single module.

```json
{
  "operation": "dependency_tree",
  "path": "orders",
  "module": "orders-api",
  "name": "org.springframework:spring-web",
  "limit": 10
}
```

Each record has a source, a confidence label, a worktree-relative path and a module and range when known. A build fact can identify a directory without a line. `complete: false` and `reasons` identify missing services, filtered inputs and unresolved behavior. Static references cannot prove that a method is never called. Spring results describe the static model and default configuration scenario. Live profile choices, reflection and dynamic SQL may affect the result.

Request up to 50 records at a time. Repeat the same query with `cursor` set to the previous `next_cursor`. For an incremental update, omit the cursor and put the prior `revision` in `since`. Review both new records and removed IDs. If the snapshot expired, start a fresh query. Pages and revisions belong to the current conversation or paired connection. A revision is a point-in-time view, so review a refreshed result before using it for a change.

### Connect an external agent {#java-context-mcp}

On macOS and Linux, register the [Java stdio adapter](https://github.com/Refinex-Space/luma/blob/develop/tooling/java_context/MCP.md) from a trusted copy of the matching Luma checkout with Codex CLI, Claude Code or OpenCode. In the Java Context view choose **MCP → Share Java context via MCP**. Give the client the one-time share ID, then allow only the connection you just requested. Use **Stop sharing Java context** to disconnect. One connection can read the selected worktree for up to ten minutes. The receiving client may send those results to its own provider.

在已保存的 Java 文件中，把光标放到符号上，执行「显示 Java 上下文」。先核对来源、位置和候选关系，再点「添加到智能体草稿」。草稿不会自动发送。外部工具需要单独批准连接，切换项目或更换客户端时请先停止共享。查看已添加的 JSON 时可点击折叠标记展开。

## Move Java statements and declarations {#java-structured-editing}

Place the caret inside a call and press {#kb editor::MoveStatementUp} or
{#kb editor::MoveStatementDown}. A multiline call moves as one statement.
On a method declaration, the same commands move the method with its Javadoc
and annotations. To move individual lines, use {#kb editor::MoveLineUp} or
{#kb editor::MoveLineDown}.

Moving into a single-statement branch can add braces. When a new block is
needed, these commands and {#kb editor::CompleteStatement} read the file's
`ij_java_brace_style` from EditorConfig. Check the resulting scope and
execution order. One undo restores the edit and your selections. If the
Java parser is still loading or the selection crosses unrelated scopes,
the structural command leaves the text alone.

With multiple selections, {#kb editor::ToggleCase} switches all of them
in the same direction. A caret with no selection acts on its word.
Java escape sequences keep their spelling.

## Java navigation and usages {#java-navigation-and-usages}

Open the top-level folder of a trusted local project and wait for JDT LS
to import its modules. Place the cursor on a Java symbol and open the
editor context menu or **Find Action**.

| Action                                     | What you can do                                                                                                         |
| ------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------- |
| Go to Definition or Go to Implementation   | Follow a resolved declaration or choose an implementation across imported modules.                                      |
| Find All References                        | Open the editor's reference results, including the declaration when JDT LS returns it.                                  |
| Find Java Usages                           | Keep a list of static uses open in the bottom dock while editing. The search excludes the declaration.                  |
| Show Supertypes or Show Subtypes           | Filter the type list, follow another level, switch direction, or go back. Press Enter to open the selected declaration. |
| Show Incoming Calls or Show Outgoing Calls | Inspect callers or callees of a method.                                                                                 |
| Toggle Project Symbols                     | Search for workspace symbols and library classes returned by the server.                                                |
| Rename                                     | Request a semantic rename. Review the affected files before saving.                                                     |

### Navigate to a parent or an override {#java-method-hierarchy}

Press {#kb java::GoToSuper} on a class, a method name or inside a method.
On a call inside a method, this follows the enclosing declaration. Use
{#kb editor::GoToDefinition} to follow the call itself. A single verified
parent opens directly. If both an interface and a base class declare the
method, choose the declaration you need. Use **Back** to return to the
original caret.

Press {#kb java::ShowMethodHierarchy} to see the methods above and below the
current declaration. Filter by name, package or path. Use **Parent Methods**
or **Implementations** to follow one direction. Tab expands the selected
declaration and Shift+Tab returns to the previous level. Enter or F4 opens
the selection. Esc closes the list or cancels a pending lookup.

A class that only inherits a method can connect two declarations without
being an override itself. To inspect those types, choose **Show Supertypes**
or **Show Subtypes**. Private and static methods do not participate in
overriding. If only part of the hierarchy is available, review individual
candidates. Reopen the hierarchy after editing a source or changing modules.

### Trace a value through a static call

Wait for JDT to finish importing your trusted local project. Place the caret
on a local variable or parameter and choose **Value Sources** or **Value Uses**.
Follow the argument into the called static method, then follow its return value
back to the corresponding call. Filter by method or file path. Press `Enter`
to open the selected expression.

A trace can follow a chain of declared module dependencies one call at a time.
Production code cannot follow a test-only dependency. A missing source root,
ambiguous binding, generated file or unresolved project import can stop the
trace. If you edit a file or refresh the model, run the trace again.
See [Finding and navigating](../finding-navigating.md#trace-values-inside-a-method).

### Inspect usages while editing {#inspect-java-usages}

In the Java Usages list, press R for references or I for implementations.
Use Left and Right to switch scope. **Project** groups production, test and
unclassified sources. If source roots disagree, Luma leaves the scope
unclassified. **Libraries** lists JDT class locations. Press Enter on a group
to expand or collapse it. On a result, press Space to preview the source and
Enter or F4 to open it.

The panel tracks the original symbol as files change. It discards outdated
locations and waits for JDT LS to confirm build changes before querying
again. Press Escape to cancel a query and F5 to retry. After replacing the
symbol or restarting JDT LS, run the search again from the declaration.
**Partial results** can indicate an incomplete classpath, missing project
metadata or omitted locations. A single partial result still requires
confirmation in the Code Lens popup. An empty list cannot rule out framework
callbacks, reflection, injection or generated callers.

### Navigate library sources {#java-library-sources}

Place the caret on a reference and press {#kb editor::GoToDefinition}.
When JDT LS identifies a local source attachment, Luma opens it in a
read-only tab. You can search for uses or explore types from that tab.

When a dependency has no source attachment, Luma can display a read-only
**Compiled declaration** from the class file in the imported JAR. This view
shows signatures and type relationships. It omits method bodies and constant
values. If a member name matches several overloads, navigation stops at the
type. Press {#kb pane::GoBack} to return to the reference, then start
**Find Java Usages** there. Use {#kb pane::GoForward} to revisit the tab.

Use a trusted, unshared local project. If the dependency or target Java
version is ambiguous, check the classpath in **Project Structure → Libraries**.
Attach a matching source JAR or install a JDK with `src.zip` to inspect
implementations. After reloading, follow the reference again.

Luma disables decompiled-reference search and automatic Maven and Eclipse
source downloads by default. It checks for an attachment before requesting
class content. These settings do not enforce network isolation for the
language server. For environments that require offline operation, restrict
the server process's network access as well.

### Configure semantic feedback {#java-semantic-feedback}

Java combines Tree-sitter and JDT LS semantic highlighting by default.
Hover over a declaration for its signature or a warning for details.
Document highlights, signature help, literal argument hints, and import
actions use the capabilities of the running server. Enable **Toggle Code
Lens** in the editor or set `code_lens` to `"on"` to see reference and
implementation counts. Click a count to query the symbol again.

The following settings keep Code Lens visible, use syntax highlighting
alone for Java, and hide inlay hints for Java.

```json [settings]
{
  "code_lens": "on",
  "languages": {
    "Java": {
      "semantic_tokens": "off",
      "inlay_hints": { "enabled": false }
    }
  }
}
```

JDT LS publishes compiler diagnostics for unresolved types, invalid calls,
unreachable code, deprecated APIs and unused declarations. Luma supplies
temporary Eclipse preferences for unused parameters, excluding overrides,
implementations and documented parameters. If you set
`lsp.jdtls.settings.java.settings.url`, your Eclipse preferences take
precedence. Luma leaves project files unchanged.

Unused fields, private methods and parameters retain their original warning
and quick fixes. Hover explains possible implicit uses. Check runtime
bindings before deleting code. Project usage counts and Code Quality
inspections are separate sources of evidence. Open [Java Inspections](../code-quality.md#java-inspections) to compare reports, filter rules and review fixes.
Use [Java Quality and Security](../code-quality.md#java-quality-review) to combine these results with local build and dependency reports.

Luma starts the standard JDT LS Java launcher with
`-Djava.import.generatesMetadataFilesAtProjectRoot=false` by default. This
keeps generated Eclipse metadata in the server workspace. An explicit
launcher argument takes precedence. Existing project descriptors remain in
place. For a custom launcher, set the equivalent JVM option yourself if needed.

## Go to related symbols {#java-related}

In a trusted, local, unshared project, wait for Java import to finish and
save the file. Place the caret on a declaration and press {#kb java::GoToRelated}.
You can also choose **Navigate → Go to Related Symbol** or use the editor
context menu.

- On a Spring injection point, follow the matching Bean definitions. From a
  Bean declaration, look up its injection sites.
- On a request mapping or a controller method, switch between the handler,
  inherited interface method and mapping annotation.
- On a property key in YAML or a properties file, find Java bindings and
  other definitions. From the Java field, follow the same links back.
- On a MyBatis method or XML statement ID, navigate between the declaration
  and mapping. Entity fields can also lead to a
  [cached database column](../database.md#java-mapping-cache).

A single verified result opens directly. If there are alternatives, uncertain
matches or partial results, filter by symbol, module or file. Check the
owning module and line before pressing Enter. Use **Back** to return.
Esc cancels a pending lookup or closes the list.

Spring links use the [Spring Tools](#spring-tools) index.
[Persistence mappings](#java-persistence) use the local JDK reader.
The lookup does not start your application, send HTTP requests or run SQL.
If the index, source or active database changes, run the command again.

## Explore Java persistence mappings {#java-persistence}

Save the Java or XML file in a trusted local project. Wait for JDT LS to import
the modules. Choose **Java Persistence** in the editor menu or run
`java::ShowPersistence` from **Find Action**. You can explore the mappings
without a database connection.

- Select **Entity** to see a JPA type and its table. **Attribute** shows the
  Java member, access mode, column and identifier generation strategy.
  **Relationship** links an owning or inverse association to the related type
  and, when available, its join column or `mappedBy` member.
- Select **Repository** to follow Spring Data's domain type through generic
  base interfaces. **Derived query** shows recognized property paths.
  A method such as `findByLoginAndOrganization_NameOrderByIdDesc` can lead to
  `login`, `organization.name` and `id`. JPQL names are resolved against
  entities and properties. Native SQL uses database identifiers.
- Open a Hibernate `.hbm.xml` or JPA mapping XML file to inspect mapped
  classes, fields, identifiers and named queries. An explicit XML override
  can change the physical column associated with a Java declaration.
- Put the cursor on a MyBatis interface method or statement ID and run
  `java::GoToPersistenceMapping` to follow its counterpart. **Mapped statement**
  shows a read-only SQL preview. Use **Parameter** and **Result map** to
  trace placeholders, properties and result labels. Dynamic templates
  depend on runtime parameters. Luma does not evaluate their expressions.

Use the search field to filter names, files, columns or query text. Press
Enter to open the selected location. If several declarations share a name,
review the module and **Related locations**. The shortcut opens a target
only when the report can identify one counterpart. Save and refresh after
an edit or import. Literal values and comments can be hidden in the preview.
Open the original declaration to see the complete query.

Luma uses a JDK 25+ reader with annotation processing disabled. It examines
saved sources and mapping files under imported source and resource roots.
The reader uses the local module graph and available API libraries. The
report flags incomplete inputs. Runtime naming strategies, active persistence
units, vendor-specific SQL and dynamically registered mappers can change the
mapping. Confirm inferred names in the application configuration.

For an optional comparison with the current catalog, see
[Check Java mappings using cached metadata](../database.md#java-mapping-cache).

## Annotation processing and generated sources {#java-annotation-processing}

Open a trusted local folder, wait for JDT LS to import the module and save
the Java file. Choose **Java Annotation Processing** from the editor menu or
run `java::ShowAnnotationProcessing`. The report follows the selected file
and source set. Use the category list or search field to narrow the results.
Press Enter on a linked result to open its declaration.

### Inspect a processor path

- **Maven**. Sync the reactor in the Maven panel. Luma reads the effective
  compiler plugin configuration for main and test compilation, including
  selected processor classes, path coordinates, processing mode and generated
  directories. When available, it reads the JSR 269 service descriptor from
  the local repository. A declaration or service entry alone cannot confirm
  that the compiler ran the processor.
- **Gradle**. Choose **Import from Gradle** and review the prompt. The import
  uses the [Gradle launcher](#gradle-version-and-jvm) for this build. It evaluates
  project configuration and reads each Java compile task's processor path,
  provider declarations, compiler and output folder. Dependency resolution
  uses `--offline`. The wrapper can still download its distribution. Only
  approve projects and wrappers you trust. The import does not request a
  compilation. Open the folder containing `settings.gradle` or
  `settings.gradle.kts` and import again after build configuration changes.

During an existing JDT LS Gradle import, Luma contributes the compile task's
generated directory to the Eclipse model. This keeps generated Java visible
to the editor without changing the build's source sets. Luma defaults
`java.import.gradle.annotationProcessing.enabled` to false. If you enable
Gradle annotation processing inside JDT LS, JDT controls its own generated
directories. Project builds can execute processors.

### Navigate generated code

| Goal                            | Steps                                                                                                                                                                                                                          |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Find a Lombok getter or builder | Open the declaring class and select **Generated members**. A getter can point at its field and a builder at its annotation. These members can exist without generated Java files.                                              |
| Open a MapStruct implementation | Build the module. Put the cursor on the mapper interface or method, open the report and follow **Generated implementation**. Open the report on the generated type to follow **Original declarations** back to its supertypes. |
| Inspect another processor       | Select **Processors** and **Generated roots**. AutoValue, Dagger, QueryDSL and custom processors appear when reported by the build. Source links require a relationship that JDT can resolve.                                  |
| Investigate a failure           | Follow the compiler or JDT link in **Diagnostics**. Inspect the Maven console or Gradle output and check the compiler JDK, selected processors and active profile.                                                             |

Luma protects Java files under confirmed generated roots from editing,
formatting, refactoring and overwrites. Edit the original declaration, run
your normal build, then refresh the report. Generated paths can be ignored
by Git. Renaming a handwritten package to `generated` does not designate a
processor output.

A failed build can leave Java files behind. Removing a processor can also
leave a successful incremental build that reused older output. Run a clean
build after changing the processor path. Missing or partial metadata is
marked in the report. It does not establish that a processor is unused.

### Configure Lombok

The Java extension normally provides the Lombok agent for JDT LS. To select
a trusted agent, set `lsp.jdtls.settings.lombok_jar` in your **user settings**
to an absolute path outside all open worktrees and restart JDT LS. Project
settings cannot select that JAR. A custom JDT LS binary must include its own
agent in its launch arguments. Luma enables generated document symbols by
default. An explicit `java.symbols.includeGeneratedCode` preference takes
precedence.

The compiler also needs Lombok on its processor path. Check compatibility
against the JDK that runs the compiler, which can differ from the module's
target release and the JDT LS runtime. When combining Lombok 1.18.16 or newer
and MapStruct, check for
[`lombok-mapstruct-binding`](https://mapstruct.org/documentation/stable/reference/html/#lombok).

## Java refactoring {#java-refactoring}

Save your files and wait for JDT LS to finish importing the project.
Refactoring requires a trusted, local, unshared worktree. Open a Java source
file and choose **Java Refactoring** from the context menu or run
`java::Refactor` from **Find Action**. For a rename, use **Rename**
on the symbol, type its new name, and press Enter to open the preview.

Choose **Code → Generate…** ({#kb java::Generate}) to generate members. JDT LS can offer constructors, accessors, method overrides, `equals` and `hashCode`, `toString`, or methods that delegate to a field. In a selection list, press `Space` to toggle a member. Review the diff before choosing **Apply and save**, especially when a method already exists.

Use {#kb editor::RefactorThis} to choose a refactoring. You can also request an operation directly with {#kb java::ExtractMethod} for an extraction, {#kb java::ChangeSignature} for a signature change or {#kb java::Inline} for inlining. If the selection is ambiguous, choose a candidate. If no matching operation is available, adjust the selection and try again.

JDT LS supplies the operations for the current symbol, selection, and
diagnostics. The available choices depend on the server and project.

| Goal                                                   | What to select                                                                                                |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| Extract a method or variable, or introduce a parameter | Select a statement or expression. Check whether the action replaces one occurrence or all occurrences.        |
| Inline a method or variable                            | Select the declaration or use and check the proposed changes at each call site.                               |
| Change a signature                                     | Select the method name. Check visibility, return type, and parameter order.                                   |
| Move a class or member                                 | Select the declaration. Choose a destination offered by JDT LS. A class move needs an existing package.       |
| Extract an interface                                   | Select the type, name the new interface, and choose members. The interface is created in the current package. |
| Generate constructors, accessors, or overrides         | Select the class or field. Select the required constructor and members when prompted.                         |
| Implement methods, change a type, or organize imports  | Use a matching diagnostic or source action supplied by JDT LS.                                                |

In **Change Signature**, edit the parameter table. Select a row and press
`Alt+Up` or `Alt+Down` to move it. Luma keeps the original argument
associated with that row. To add a parameter, click **+** or press
`Alt+Insert`. For a new `boolean verbose` parameter, enter `false` under
**Call site default** to pass `false` at existing calls. Use `Tab` to move
between fields. Check the signature preview and the edits at each caller.

### Review and undo a change {#java-refactoring-preview}

Use the file picker or the Left and Right arrows to review each change.
Press `Tab` to inspect the affected modules, files, and related tests.
Select a test to see the static call path. Test discovery checks the
module, class, method, and declaration. You still need to run the test
to get a result.

Press `Escape` to cancel. **Apply and save** writes the entire set of
changes. Luma rechecks file versions, permissions, the Git checkout, and
destinations before saving. Closing the last editor for a file that was
open in the preview also invalidates the changes. Use **Refresh preview**
when available, then review the new result before confirming. Close a
file before requesting an operation that deletes it.

To reverse the last successful refactoring in this project session, run
`java::UndoRefactoring` and review **Undo and save**. The reversal includes
file creation and renames. A subsequent edit can invalidate the reversal.
On a write error, Luma attempts to restore the original files in reverse
order. If another program changed one of them during the operation, check
the reported backup before making further edits. A process or power failure
can interrupt recovery.

Run the affected build and tests after applying the change. Moving a service
outside a component scan or adding a constructor can break Spring startup
even when compilation succeeds. Where available, the preview shows related
Spring Tools bean, injection, and configuration information. Luma changes
XML and configuration files only when the semantic edit includes them.
Review reflective uses, binding names, and external mappings separately.

Luma rejects incomplete edits and unsupported commands. The tested JDT LS
1.62 setup did not supply a safe delete operation or a supported whole-package
move. The preview excludes generated, private, linked, and read-only files.
The limits are 512 paths, 8 MiB per UTF-8 file without a byte order mark,
and 32 MiB of original text per preview.

## Inspect JVM bytecode and recordings {#jvm-intelligence}

Open a trusted, local, unshared folder and run `jvm::ShowJvmIntelligence`
from **Find Action**. In the Java editor, choose **JVM Intelligence**
from the context menu. Use **Files → Open file…** for an existing artifact
inside the worktree. Keep dumps in a local folder outside version control.
Luma rejects private, excluded and linked paths.

### Follow a compiled instruction

1. Save the Java file, compile its module and wait for JDT LS to finish
   importing. Place the cursor inside a named type and open **JVM Intelligence**.
   Luma reads the output for that source set. It does not start a build.
2. In **Bytecode**, select an instruction with a source line and choose
   **Open source**. The editor opens the line recorded by the compiler.
   Several instructions can share one line. Use the search field to filter
   the current section by method name, descriptor, offset or instruction.
3. If a link is unavailable, check the module output, compiler line tables
   and unsaved changes. Recompile and choose **Analyze again** after a change.
   You can still inspect a standalone class without a source link.

**Class**, **Methods**, **Fields**, **Annotations**, **Signatures** and
**Constant pool** show the compiled structure. String literals and annotation
values are hidden. Class files are limited to 16 MiB and linked UTF-8 source
files to 4 MiB. The reader uses a JDK 24 or newer from [JDK Manager](#jdk-manager).
The selected class is read as data and never loaded into the reader JVM.

**Compatibility** compares the class version with the module's compiler
target when available. Use the release selector to check another target.
For example, a class version of `65.0` requires Java 21 or newer. A preview
class requires its exact release with `--enable-preview`. **JDK API** checks
references against the inspection JDK's release symbols. A check mark means
the symbol was found, a cross means it was absent and a question mark means
the reader could not establish availability. This check cannot guarantee
that third-party libraries will link at runtime.

### Read a local dump or flight recording

| File                                                | What to look for                                                                                                                                          |
| --------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Uncompressed HotSpot `.hprof`                       | The histogram groups instances and arrays by their serialized payload. These byte counts exclude object headers and do not measure retained heap.         |
| HotSpot text thread dump such as `.tdump` or `.txt` | Compare Java thread states and top stack frames. The deadlock count comes from the JVM's own report.                                                      |
| Completed `.jfr` up to 512 MiB                      | Check event counts, GC pauses and recorded heap samples. Missing events can reflect recording settings. The JDK 21+ reader uses a private temporary copy. |

Analysis runs in the background. Choose **Cancel** to stop a read.
Large reports indicate when rows were omitted or shortened.

### Check options and inspect a running JVM

**JVM arguments** checks common heap sizes, collector choices and release
constraints locally. It never launches Java with the supplied text. Leave
credentials out of this field. Unrecognized flags may need a vendor-specific check.

**Runtime → List local JVMs…** asks for permission to discover processes
owned by your account. Selecting a target requires a separate confirmation
for one attachment. A JDK 17+ with `jcmd` reads the JVM version, uptime and
GC heap summary. The request can fail if the target exits, changes identity,
disables attachment or uses an unsupported diagnostic format. Refresh the list
if it expires. Opening a file requires no process discovery or attachment.

## Spring Framework and Spring Boot {#spring-tools}

Open a trusted, unshared local folder with the project's Java modules.
Open a Java file and wait for JDT LS to finish importing the project.
Luma checks the imported libraries for Spring Framework and Spring Boot
classes and version metadata. A library present only on the test classpath
does not enable production Spring support.

### Connect Spring Tools {#connect-spring-tools}

1. Get the [Spring Boot language server](https://github.com/spring-projects/spring-tools/wiki/Developer-Manual-Integrate-Language-Server-Into-Client)
   from a trusted Spring Tools distribution. Keep its executable JAR and
   adjacent `lib` directory together outside your workspace.
2. Open **Project Structure → Build tools → Language services**.
   Select a JDK 21 or newer for **Spring Tools**, or let Luma find a
   compatible installation. The language server has its own JDK.
   JDT LS and the application keep their separate JDK selections.
3. Under **Spring Tools JAR (user)**, click **Choose trusted JAR…**
   and select `spring-boot-language-server-…-exec.jar`. Review the
   path and choose **Apply**. This allows Luma to run that executable
   in trusted Spring projects on this computer. **Discard Changes** cancels
   your edits. Use **Clear binding** and **Apply** to disconnect the server.
4. Open a Java file in a Spring module. After the import completes,
   check the service status or open **Spring Beans**.

The shortcut action {#action spring::SelectSpringLanguageServer} saves
your selection immediately. A project cannot set the executable path.
If the service stops responding, use **Restart service** in Project Structure
or {#action spring::RestartSpringLanguageServer}. After a build file
change, reload the Java project first so the new service receives the
updated module classpaths.

### Navigate beans and injection points {#spring-bean-navigation}

Use the Java context menu or **Find Action**.

| Action                         | Result                                                                                                            |
| ------------------------------ | ----------------------------------------------------------------------------------------------------------------- |
| `spring::ShowSpringBeans`      | Find a bean or confirmed Boot main method by name, type or module. The footer shows the imported Spring versions. |
| `spring::GoToSpringBean`       | At an injection point, inspect matching definitions and open one with Enter.                                      |
| `spring::FindSpringInjections` | At a bean definition, find candidate consumers and jump to their injection points.                                |

The picker uses Spring Tools' static index, including factory methods,
composed annotations, qualifiers and type hierarchies. It checks which
modules can see each definition. A primary candidate can appear first
while alternatives remain available. Check profiles, conditions and
auto-configuration before inferring which bean a running application uses.
Luma does not attach to an application to build this list.

Save changes before navigating the index. A partial result can indicate
an unresolved dependency, missing compiler output, an unsupported
archive, an unverified JDK or a module still being indexed. Rebuild the
affected module if its generated classes or metadata are missing.

### Explore the Spring Bean Graph {#spring-bean-graph}

[Connect Spring Tools](#connect-spring-tools) and save your changes.
In a trusted local workspace, place the cursor on a bean declaration,
an injection point or a `@Bean` method name and choose **Spring Bean Graph**
from the Java context menu. You can also run `spring::ShowSpringBeanGraph`
from **Find Action**. If the selection has no unique match, select a
bean in the explorer.

Arrows point **from the consumer to a candidate dependency**. Select a
neighbor to center the graph on it. Expand either side to page through
larger sets. In **Injection points**, choose a candidate name to open its
definition or the file and line to open the injection site. Factory methods
also link to the declaring configuration when Spring Tools reports it.

- Press `/` to search by bean name, alias, module, type, qualifier, profile or
  injection. Use Up and Down to select a result and Enter to open its source.
  With the graph focused, Left and Right follow the first visible consumer
  or dependency.
- **Strong match** indicates a static match such as a unique visible type,
  an explicit qualifier or a unique primary candidate. Other matches remain
  inspectable. **Unknown** marks missing or insufficient evidence. Select
  **Uncertain** to review these cases.
- **Cycles** shows groups with direct or indirect return paths. A possible
  cycle relies on at least one tentative match. Deferred provider or lazy
  injection links do not count as eager cycles. A cycle alone cannot tell
  you whether the application will start.

Choose **Simulate conditions** to try Spring profiles such as `dev,local`
and simple non-sensitive properties such as `feature.enabled=true`.
Use `!legacy.mode` to simulate an absent key. An empty assignment such as
`legacy.mode=` means the key exists. An omitted key stays unknown.

Choose **Apply** to compare the candidates. For a
[boolean property condition](https://docs.spring.io/spring-boot/api/java/org/springframework/boot/autoconfigure/condition/ConditionalOnBooleanProperty.html),
each named key must equal the requested boolean, which defaults to true.
Only an explicitly absent key uses `matchIfMissing`. **Reset** clears the
simulation. This view does not read your environment, edit configuration
files or change a running service.

The graph uses the current static Spring Tools index and JDT member ranges.
It can identify an indexed auto-configuration class or a `FactoryBean`
without knowing which conditions will pass or which object a factory will
return. Dynamically registered beans may be absent. An incomplete index or
a candidate limit means that additional relationships may exist. Refresh
after a build or a project import if dependencies are missing.

### Explore Spring MVC and WebFlux endpoints {#spring-endpoints}

[Connect Spring Tools](#connect-spring-tools) in a trusted local workspace and
save your changes. Choose **REST Endpoint Explorer** in the Java context menu
or run `spring::ShowSpringEndpoints` from **Find Action**.

- Start on a handler, mapping annotation, interface method or class path to
  find its endpoints. When several handlers share a declaration, choose a
  result from the list.
- Press `/` to search. Combine a controller, an HTTP verb and a path, for
  example `ItemController GET /v2/items/42`. A concrete URL can match a path
  variable such as `{id}`. Search does not send a request or evaluate arbitrary
  Java regular expressions.
- Use Up and Down to select a route. Enter opens its handler when available.
  Shift+Enter opens the mapping declaration, which can be in another module.
  The detail view links to class mappings, parameter declarations, other
  paths for the same method and possible conflicts.

Each row represents a path. Check its methods, query and header conditions,
accepted request and response media types, and parameter bindings. **Any**
means the annotation declares no HTTP method restriction. Two handlers can
share a URL and still have different conditions. A possible conflict means
that the static mapping conditions agree. Profiles, separate application
contexts and custom dispatch rules can still change the result.

Luma uses the Spring Tools index and the current Java module graph. For
annotation details it starts a short-lived local reader with the selected
Spring Tools JDK and server distribution. The reader analyzes saved Java
sources in memory with annotation processing disabled. It does not load
application classes or launch your application. If the distribution lacks
the required compiler or Spring libraries, the view can show limited
Spring Tools results. Inherited mappings and request conditions may be missing.

The explorer shows static evidence. It can also display functional router
expressions indexed by Spring Tools and use JDT to locate an unambiguous
handler. Runtime registrations, custom conditions, dynamic path prefixes
and application-specific version strategies may be unknown. The explorer
does not attach to running processes or query Actuator.

### Complete Spring configuration {#spring-configuration-completion}

In an existing `application.properties`, `application.yml` or
`application.yaml` file, type a prefix such as `server.po`, or type
`po` under a YAML `server:` key. Use the normal editor completion menu.
Profile-specific and `bootstrap` variants are supported. Spring Tools
reads [Spring Boot configuration metadata](https://docs.spring.io/spring-boot/specification/configuration-metadata/format.html)
on the module's classpath. The leading suggestions can show a type and
default value after resolution. The first resolution can take several seconds.

Luma supplements Spring Tools with metadata from the module's classpath,
project metadata and visible Java declarations. In a saved file, hover a
key for its type, description, default, suggested environment name and
source files when available. **Go to Definition** can take you from a
configuration key to a bound field or `@Value` and from Java back to the
configuration. For example, `demo.client.display-name` can bind to a
`displayName` field. Create and save new files before using Spring Tools.
Private, ignored, external and oversized documents are excluded from
editor synchronization.

The service runs with an isolated home and environment. Automatic live
connections, the built-in web application, JMX and the Spring MCP server
are disabled. For strict offline operation, restrict process network access
at the OS level.

### Compare Spring configuration {#compare-spring-configuration}

In a trusted local workspace, save your changes and run
`spring::ShowSpringConfiguration` or choose **Spring Configuration** from
the Java or application configuration context menu. If several applications
consume the same library, select the application whose settings you want
to inspect.

1. Choose Spring profiles for columns A and B in activation order. The last
   profile has the highest priority among profile-specific files in a
   location. Maven profiles and Gradle build settings stay separate.
2. Select **Changed** to compare effective settings. The first source
   in each column has priority. Select a file and line to open the key,
   or choose a Java binding to open its declaration.
3. Use **Simulate in B** to put the suggested environment name ahead of file
   sources. For example, `DEMO_CLIENT_DISPLAYNAME` corresponds to
   `demo.client.display-name`. Simulation uses names only and never reads or
   writes your shell environment. Clear the simulated names to undo it.

The comparison covers main resource roots, including the `config` directory,
profile-specific files, multi-document YAML and explicit classpath
`@PropertySource` properties files. A higher-priority list replaces the
lower-priority list as a whole. If a base list has two items and the active
profile supplies one, the comparison hides the old second item.

The explorer displays source locations and metadata defaults. Application
values stay out of the results. Sensitive settings hide their descriptions
and defaults. Review the problem filters for duplicate keys, conflicting
spellings, invalid scalar types, deprecation replacements and possible
unknown keys. Unknown-key checks require evidence for the surrounding
namespace. A missing metadata file alone does not make a key invalid.

Luma uses a short-lived reader with your configured Spring Tools JDK and
server libraries. It processes selected sources in memory, with annotation
processing disabled. Search and profile changes reuse the saved snapshot.
The comparison is static. External imports, custom loaders or converters,
cloud activation, YAML aliases and live runtime registrations may leave
gaps. When the reader is unavailable, some metadata and Spring Tools
suggestions may still work.

### Trace microservice calls and routes {#microservices-explorer}

Open a trusted local Spring project, wait for the Java and Spring Tools
imports to finish, and save your changes. In a Java file or an application
configuration file, choose **Microservices Explorer** from the context
menu. In **Find Action**, run `spring::ShowMicroservices`.

Search by service name, Java caller, path or HTTP method. Use the module,
kind and source filters together. Press Enter to open a row's source.
Shift+Enter opens a unique related location or focuses the list of
candidates. Opening the explorer from a selection also shows incoming
references to that declaration.

- **Feign** links calls to a client interface and its HTTP mapping, including
  supported inherited mappings. For example, follow an order service's
  `inventory.stock` call to its client declaration, then inspect the
  inventory controller that matches the method and path. A service name
  can match several local modules. The matching controllers are candidates.
- **Gateway** shows configured route IDs, paths, methods and load-balanced
  targets. A route predicate describes the incoming request. Routing filters
  may change the path before it reaches the service.
- **Service discovery** and **Configuration sources** show declarations,
  switches and imports, including Spring Cloud Config, Consul and Nacos.
  **Build dependencies** shows libraries identified on the production
  classpath. A client configured with a direct URL bypasses lookup by
  service name. The URL itself is withheld.
- **Launch configurations** links to application entry points. When a
  row identifies a local Boot application, open it in
  [Services](#spring-boot-dashboard) to select the module without starting it.

Enter comma-separated Spring profiles and apply them to compare static
targets. This leaves application launch profiles and Maven profiles
unchanged. External configuration, conditional registration, custom Feign
contracts, dynamic routes and expressions may leave parts of the graph
unresolved. Refresh after changing launch configurations or external
inputs. The explorer does not import remote configuration.

#### Read a local registry snapshot {#microservices-registry}

Select an eligible service or call, choose Consul or Nacos, enter the
registry's local port and choose **Read once**. Review the service name,
provider and port before confirming. Each confirmation permits one HTTP
GET to `127.0.0.1`. Consul uses the default datacenter. Nacos uses the
public namespace and `DEFAULT_GROUP` through its v1-compatible endpoint.
Luma sends no credentials and follows no redirects.

Only visible instance counts and health counts appear in the snapshot.
It expires after 60 seconds. An empty response may reflect the registry's
scope or access limits. It does not establish that the service is offline.
Switching selections or losing project trust clears the snapshot. Static
matches remain independent of these observations.

### Run Spring Boot applications in Services {#spring-boot-dashboard}

Open the main class and press {#kb spring::ShowBootDashboard}, or choose
**View → Tool Windows → Services**. The tool window keeps your editor
open. It lists applications in trusted, unshared local projects where
Spring Tools identifies the Boot entry point and JDT LS confirms the
main method. If you have not [connected Spring Tools](#connect-spring-tools),
choose **Java Application…** to run a Java main class directly.

1. Select the application and check its module. Choose **Java**, **Maven**
   or **Gradle**. For Java launches, you can also edit **Active profiles**
   and **Server port** in **Run → Java Application…** for a detected Boot
   entry point. Pick the saved configuration on the main toolbar to run it
   even when you are editing a different module.
2. Choose the application JDK or keep the inherited selection from
   [Project Structure](#jdk-manager). Enter profiles separated by commas,
   such as `dev,local`. Leave the working directory empty to use the module
   directory, or enter a path relative to the workspace root. Leave the
   port empty to use the application's settings, or enter `0` for a free port.
3. Enter JVM options such as `-Xmx512m -Djava.awt.headless=true` and
   program arguments such as `--spring.application.name=orders` in their
   respective fields. Quote individual arguments that contain spaces.
   Enter one environment variable per line. A name alone inherits the
   value. A `NAME=value` assignment lasts for the current project session.
4. Choose **Run** or **Debug** and inspect **Logs**. Debugging requires
   the [Java debug tools](#debugging). You can restart a running debug
   session with {#kb debugger::RerunSession} in **Debug**, even before the first breakpoint.
5. To run a second instance, save a copy with another name and a different
   or random port. **Restart** replaces the selected instance. **Stop**
   ends that instance. Review its exit status and logs after an error.

With the service list focused, press Up or Down to select an instance,
Left for its configuration, Right for logs and {#kb spring::OpenServiceSource}
to open the main method. Use {#kb spring::RerunService} to run it again.
Press Enter to edit an idle configuration. Tab moves between fields and
Escape returns to the list. Your draft survives reindexing of the same
application. Revoking project trust stops the services and clears drafts.
Luma keeps up to 1,500 log lines per instance in memory. Review logs for
application data before sharing them.

| Runtime | How Luma launches the application                                                                                                                                                                                                                                                                                                  |
| ------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Java    | Builds through JDT and uses its runtime classpath and module path.                                                                                                                                                                                                                                                                 |
| Maven   | **Import Maven project** first. Luma uses the synced reactor, Wrapper and Maven settings to run `spring-boot:run` on the selected module. The module needs the Spring Boot Maven Plugin and resolvable upstream artifacts. Align explicitly configured Maven runner and toolchain JDKs with the application JDK, or use Java mode. |
| Gradle  | Uses the Wrapper when present. A temporary initialization script selects the actual `bootRun` task by module directory, including renamed subprojects. The selected application JDK must be available to Gradle's toolchain service.                                                                                               |

Spring profiles apply to the application. Configure Maven build profiles in
the [Maven panel](#maven-projects). Build scripts and plugins can execute
project code. Review them before trusting a workspace.

**Save** stores a local configuration for this project under
`spring-boot` in Luma's configuration directory. Services also lists
project Java configurations whose module and launch options can be
represented in full. Edit other configurations in **Java Application…**.
To customize a project entry locally, change its name before saving.
The original configuration and build files stay intact.

Saved configurations keep environment variable names. Re-enter session
values after reopening the project. Luma saves a limited set of ordinary
JVM and application options. For a custom argument value, enter a
reference such as `--region=${REGION}` and add `REGION` to the environment
list. Keep secrets out of command-line arguments. They may be visible to
other local process tools. Prefer the application's existing secret provider.

#### Check service health

On macOS and Linux, the dashboard shows the verified JVM and its local
listening ports. A running JVM can still be starting its web server.
If the application exposes an HTTP health endpoint, select the observed
management port and choose **Check health**. Review the local address and
confirm one request. For a custom prefix, change the health path before
launching. The default is `/actuator/health`.

Each check uses one loopback HTTP GET. Luma sends no credentials, follows
no redirects and displays only the root health status. The dashboard
distinguishes denied access, a missing endpoint and a failed check.
Luma does not enable Actuator, change endpoint exposure or automatically
attach to applications. HTTPS-only endpoints, arbitrary URLs and paths
that do not end in `/health` are unsupported.

## Gradle projects {#gradle-projects}

Open the folder that owns `settings.gradle` or `settings.gradle.kts`. For a
single project you can open the folder containing its build script. In a
workspace with several builds, focus a file inside the one you want to
inspect. Run `gradle::ShowGradleProjects` from **Find Action**, or
choose **Gradle Projects** from a build script's context menu.

When you reopen a trusted workspace, **Last sync · Read only** lets you
search modules, source sets and dependencies without starting Gradle.
If several composites include the same build, choose its owner by the
full root path. Follow a project dependency to filter the list to that
module. Choose **Refresh Gradle project** to load tasks and tests.

Check the build root and executable before approving the import. Gradle
evaluates the project's configuration, including plugins and build logic.
Luma requests an offline model without requesting compilation. The Wrapper
can still fetch its distribution, and build logic can perform its own I/O.
Only approve builds you trust. Imports and tasks run in local, unshared
worktrees.

### Inspect a build {#gradle-build-model}

For a [composite build](https://docs.gradle.org/current/userguide/composite_builds.html),
open the common workspace folder that contains the main and included builds.
Start the import from the main settings file. Luma uses Gradle 8.3 or newer
to identify each participant. In **All builds**, select the main build or
an included build by its Gradle path. The folder name beside the path helps
when the settings script has renamed a build.

For example, `:north:core:test` and `:south:core:test` can refer to different
test suites with the same class names. Choose the full task path. To see
which local project replaced an external dependency, search for
`COMPOSITE_BUILD` in **Dependencies**, open the selected module, and use
**Build configuration** to inspect its script. Press Escape to clear the
search, leave the field, or return to the previous scope.

- **Build configuration** shows the Gradle version and JVM reported by
  the running build. Select a settings script, build script or the default
  version catalog and press Enter to open it.
- **Modules** lists Gradle project paths and directories, including projects
  without Java. Select a project to narrow the other lists.
- **Source sets** shows Java and resource directories, class output,
  compiler toolchain and the explicit release target when available.
- **Version catalogs** lists library, version, plugin and bundle aliases
  visible to each project. A catalog entry alone does not put a library
  on a classpath.
- **Dependencies** shows the requesting component, configuration, requested
  and selected versions, and Gradle's selection reason. Search for
  `CONFLICT_RESOLUTION` to see version conflicts. Compile, runtime and test
  configurations can select different versions. Non-Java projects can
  expose their own resolvable configurations.
- **Tasks** shows registered, fully qualified task names. Press `/` to
  search, select a task such as `:app:test`, press Enter and review the
  confirmation. The task and its prerequisites can modify files. Press
  Escape to request cancellation. Wait for cancellation to finish before
  retrying. Stopping a task cannot undo changes it has already made.

Use the left and right arrow keys to change sections when the list has
focus. In a narrow window, open the section menu above the list. If a
dependency is missing from the local cache or a plugin cannot provide its
model, Luma marks the report as incomplete. File dependencies can also
leave gaps. A resolved graph does
not guarantee that every artifact is cached. Check the build's own reports
for task errors. Luma keeps raw build output out of the project view.

### Choose a Gradle version and JVM {#gradle-version-and-jvm}

A complete Wrapper takes precedence. Change its version using Gradle's
[Wrapper instructions](https://docs.gradle.org/current/userguide/gradle_wrapper.html)
and review the project changes. If any Wrapper files are missing, restore
the script, JAR and properties together.

For a build without a Wrapper, open **Project Structure → Build tools**.
Select the **Build root** and click **Choose Gradle installation…**. Pick
a distribution outside the open project folders, then click **Apply**.
Each build root has its own installation. **Use automatic detection**
removes the local override. Luma checks `GRADLE_HOME`, then `PATH` when
the variable is unset. Correct an invalid path or clear it before retrying.

Select **Gradle JVM** under **Build JVMs** to set the launcher
JDK for that worktree. Luma also requests this home for the build JVM.
Gradle's own daemon JVM criteria can select a different runtime. Compare
the reported build JVM with the configured launcher, the Project SDK
and the compiler in each source set. The same Gradle JVM choice applies
to processor imports and Gradle launches in the Services tool window.
Application runtimes and JDT LS have their own settings.

Save changes to build scripts, catalogs or tool settings and refresh the
Gradle project. Luma checks the selected task and build inputs again before
execution. Ordinary source edits do not run Gradle. Refresh explicitly
after changing external build logic, user Gradle properties or local caches.

## Maven projects {#maven-projects}

Open a local folder containing a `pom.xml`. In **Find Action**, search
for **Maven** and choose **Maven: Toggle Focus**. You can also click the
**m** icon on the right toolbar. Click it again to hide Maven. Right-click
the icon to move the button or dock the panel on the left, right, or bottom.
To restore the single toolbar, turn off **Layout → Side Toolbars**.
Select the top-level project and click
**Import Maven project**. Importing can execute the project's Wrapper,
extensions, and Maven plugins. Only import projects you trust.

On reopening, **Last sync · Read only** shows the modules, source and
resource roots, and dependency tree from the last sync. Choose
**Sync Maven projects** to run goals or inspect the effective POM.
If you enabled automatic import, Maven still follows that setting.

Luma keeps this structure in the local application cache for trusted,
unshared workspaces. It skips snapshots older than 30 days or with changed
build inputs. The snapshot cannot supply a launcher, a JDK or task
permissions. If you change an external setting or repository, sync again.

Luma discovers candidate POMs in the worktree. After import, a reactor
groups modules by aggregation. Expand a project or module to see
**Lifecycle**, **Plugins**, **Dependencies**, and **Repositories**.
The top-level **Maven Profiles** group controls profile activation for its
reactor. Right-click the group to reset all profile overrides for that reactor.
A profile change starts a sync. Right-click a module to open its
POM or inspect its effective model.

Right-click `pom.xml` in the Project Panel or editor and choose **Maven**.
**Sync project** reloads the owning reactor. **Generate sources and update
folders** runs `generate-sources` and reloads the model on success. Download
sources or Javadoc while online. **Ignore project** pauses a root and keeps
it visible. **Unlink Maven project** hides it. Right-click its POM again
to reverse either choice. Both choices apply to the folder and its children.

With Maven docked on the side, the bottom **Build** panel shows the latest
sync or goal, elapsed time, and filtered output. Choose **Errors and warnings**
to narrow the log. Use {#action Maven::ToggleBuildPanel} to reopen the panel.

Use the arrow keys to navigate. Click a goal once or press Space to fill
the goal field. Double-click a goal or press Enter to run it directly.
A root goal runs on the whole reactor. A module goal includes its required
projects (`-pl` and `-am`). Press `/` to enter a custom goal.

Expand a dependency to see its resolved children. Double-click it to
inspect the corresponding path in Dependency Analyzer when available.
Repositories shows IDs from the effective model and the local repository
if explicitly configured. Use **…** to open detailed views and the back
arrow to return to the tree.

| View                | What you can do                                                                                             |
| ------------------- | ----------------------------------------------------------------------------------------------------------- |
| Effective POM       | Inspect coordinates, packaging, parent, aggregated modules, and build directories.                          |
| Lifecycle           | Select a phase or enter several goals such as `clean test`. Press Enter or click **Run**.                   |
| Plugins             | Select a bound goal, or click **Load plugin goals** to query the plugin descriptor through Maven.           |
| Dependencies        | Expand the resolved tree, direct declarations, exclusions, and managed versions with their reported origin. |
| Dependency Analyzer | Follow selected and omitted paths across modules, inspect local archives, and review compiled usage.        |
| Profiles            | Inspect activation by module. Toggle a profile ID for the reactor, or reset it to Maven's default.          |
| Maven Console       | Follow progress, copy filtered output, cancel a build, and inspect test counts and the exit status.         |

The goal field accepts phases and plugin goals, without shell syntax or
command-line options. Selecting a goal fills the field. Running it can
change files or publish artifacts, depending on the goal. Review the scope
before running `clean`, `install`, or `deploy`.

The importer runs the Maven Help Plugin 3.5.1 and Dependency Plugin 3.8.1.
It reads the effective model, active and available profiles, and Maven's
resolved dependency tree. The panel shows a structured subset of the
effective POM. It omits arbitrary properties and plugin configuration that
may contain credentials. The console retains up to 2,000 filtered lines in
memory. Unrecognized plugin output may be omitted.

### Trace a Maven dependency {#maven-dependency-analyzer}

After importing a trusted local project, choose **Maven: Open Dependency Analyzer**.
Select a module to narrow the tree, or select the reactor to see all module roots.
Expand a dependency with a click or the Right arrow. Press `/` to filter by
coordinate or scope, including collapsed branches. Use Escape to return to the
tree and Enter to reveal a search result.

1. Choose **Conflicts** to see versions omitted by Maven. Follow the selected path
   to the winner, or choose an introducing dependency, a downstream dependency,
   or another occurrence in the reactor. The same artifact can resolve differently
   in two modules. Types and classifiers have separate paths.
2. Compare the declaration with the managed version, exclusions, and any
   reported scope changes. Open the POM for the declaring module, parent, or
   BOM to inspect the reported line. A transitive edge can point to the
   introducing artifact's POM without an exact line. POM and source previews
   are local and read-only. An unavailable attachment or an ambiguous module
   directory may prevent navigation.
3. Choose **Inspect local artifact** to browse packages, classes, resources,
   and attached sources. Select a class for **Open source** or **Find project
   references**. The latter requires a ready JDT LS import with a matching
   binary and an identifiable class declaration. An unavailable query leaves
   usage unknown.
4. To inspect compiled usage, choose **Compile and analyze**. This runs
   `test-compile` and `dependency:analyze-only` on the entire reactor with
   the Maven runner JDK. These goals can execute project plugins, run annotation
   processors, and write build outputs. Use the console to follow or cancel the
   build. Run the analysis again after editing inputs.

Maven's verbose tree includes omitted paths. Luma checks selected edges against
the resolved JSON tree and flags incomplete paths. Use **Dependencies** to
inspect the resolved tree independently. **Used but undeclared** means a class
was available to compiled code without a direct dependency declaration.
**Possibly unused** requires manual review. A framework, reflection, a resource,
a service provider, or an annotation processor may still need the artifact.
A module with no positive bytecode evidence provides no unused findings.

Configured repository IDs come from the effective model. Artifact origin IDs
come from local Maven tracking files and can identify a mirror. Set
`maven.local_repository` when using a custom cache. Otherwise the archive view
inspects the default `~/.m2/repository`, which may differ from Maven's settings.
The JDT classpath check compares exact binary paths. Upgrade candidates use
local release metadata or cached artifacts with simple numeric versions.
Verify compatibility, the BOM, and the dependency paths before upgrading.
Browsing the cache never downloads an artifact or edits a POM.

### Maven settings {#maven-settings}

Click the gear in Maven to open **Settings → Maven**. **Automatic** prefers
the trusted project's Wrapper, then a configured home, `M2_HOME`, `MAVEN_HOME`,
`PATH`, and a bundled distribution if available. **Use Maven Wrapper** requires
a Wrapper. Select an installation to pin its version. **Detect again** refreshes
the list without running Maven or downloading anything. Detection uses the cached
project environment or the app environment until the project shell has loaded.

Select **Override** to edit a path. Clear it to return to automatic detection.
Luma checks `maven.repo.local` in `.mvn/maven.config`, then `localRepository`
in user and global settings, then `~/.m2/repository`. Use an explicit repository
for custom launchers, shell properties or unresolved XML variables. The preview
recognizes Maven 3.9's one-argument-per-line format. To disable project options
with an installed Maven 3 launcher, turn off **Use .mvn/maven.config**. This
changes Maven's multi-module base folder. Keep the option on for Wrappers,
JVM configuration or core extensions.

Choose when to reload:

- **External changes** (default): import once, then reload on external changes
  to POMs and Maven build configuration. After editing a POM, click the Maven
  icon in the editor’s upper-right corner to save and load its changes.
- **All changes**: also import trusted roots and reload after editor saves.
- **Manual**: use **Sync project** or the sync menu in the Maven toolbar.

**Skip tests** passes `-DskipTests` to Maven goals. You can still run Java
tests explicitly. **Open or create settings.xml** and **Open or create
toolchains.xml** use the configured paths or the files under `~/.m2`.

Open **Settings → Maven** and select the project tab for build and test options.
For example, set **Build threads (-T)** to `4`, `1C`, or `1.5C`. Thread count,
failure mode and recursive execution apply to goals. Imports still read the
full reactor, and explicit module runs retain their upstream dependencies.
Console privacy filters apply at every output level. Test reruns apply to
explicit runs outside the debugger. Reset test settings to inherit the POM.

In the user tab, enable optional source, Javadoc or `annotations` classifier
downloads for online imports. Missing attachments do not invalidate the model.
Use **Maven projects** to restore ignored or unlinked roots and manage local
installations. Removing an installation from the list leaves its files in place.

Or add this to your user settings to keep imports manual:

```json [settings]
{
  "maven": {
    "auto_import": false,
    "use_wrapper": true,
    "offline": false,
    "profiles": []
  }
}
```

Set `auto_import` to `true` for all changes, or set `auto_import` to `false`
and `auto_reload_external` to `true` for external changes only.
Restoring a dock alone does not grant
permission to run Maven. Maven execution is disabled in shared and remote
workspaces. After sharing ends, sync each reactor manually before automatic
imports resume.

These optional paths accept absolute paths or `~/`. They apply only to
Maven processes launched by Luma.

| Setting                           | Purpose                                                                                                             |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| `home`                            | Maven distribution folder. Set `use_wrapper` to `false` to prefer it.                                               |
| `importer_java_home`              | JDK for imports and plugin descriptions.                                                                            |
| `runner_java_home`                | JDK for running phases and goals.                                                                                   |
| `settings`, `global_settings`     | Maven user and global settings files. Keep mirrors, server authentication, and proxy credentials in Maven settings. |
| `local_repository`                | Override Maven's local repository directory.                                                                        |
| `toolchains`, `global_toolchains` | Maven toolchain files. Maven plugins select the compiler or other toolchain JDK.                                    |

Project-specific JDK Manager choices take precedence over these Maven
defaults. The importer and runner inherit the shell's Java environment when
neither source selects their JDK. Hover over the status bar in the Maven
panel to check runtime information. The `profiles` list can contain IDs such
as `integration` or `!development` to request activation or deactivation.

**Offline** passes `-o` to Maven. Cache the import plugins and dependencies
first. If Luma cannot verify a cached Wrapper distribution, select an
installed Maven home or run an authorized online sync first. Maven offline
mode does not sandbox code run by project scripts or plugins.

If import fails, check **Maven Console**, correct the settings or POM and
click the sync icon. Luma keeps the last successful model marked as
outdated until a new import succeeds. Maven tests and builds run on saved
files. Changing a Maven profile does not select a Spring profile or change
JDT LS synchronization settings.

## Project Structure {#project-structure}

Press {#kb workspace::OpenProjectStructure} or choose **File → Project Structure…**.
Luma selects the folder containing the active file. With several folders
open, check the path at the top. Right-click a folder in the Project Panel
and choose **Show in Project Structure** to inspect its module.

In **Restricted Mode**, choose **Manage Trust** to review the selected folder.
Check the path and the project's commands and extensions. Select **Stay in
Restricted Mode** to keep builds and language services disabled for it.

Open a Java file or click **Load Java project** on the **Project** page
to start JDT LS. Under **Modules**, filter by
name or path and inspect **Sources**, **Paths**, **Dependencies**, and **SDK**.
Check inferred directory roles against the build file. **Libraries** shows
the imported Java classpath and source attachments. **Problems** lists
import issues, unresolved dependencies, cycles, and SDK conflicts.

On a large Maven project, **Project** shows when Luma is discovering modules,
reading source roots, resolving classpaths, and checking the module list.
The classpath counter shows completed modules and the total. An aggregator
POM can appear in the project tree without contributing a Java module.
Wait for **Java model ready** before checking a cross-module reference.
If a refresh times out, you can still inspect the last successful model.
Use **Reload Java project** to retry after checking the build files.

For a trusted local Maven module, open a directory from the Project Panel
and select **Mark directory as…** under **Sources** or **Paths**. Review the
preview before choosing **Edit POM**. Source and output paths replace the
corresponding module setting. Resource directories are added to the list.
Review the change in the editor, save the POM, and sync Maven. For Gradle,
open the module's build script and change the source set there.

Use **Apply** to save JDK changes locally. Changing the language level in
Luma leaves the build file intact. Check the imported Java model after
syncing the project.

### Recover an import {#recover-java-import}

1. If a language service fails to start, click **Check JDK** in the notification or select the issue under **Problems**. Verify the folder at the top. Each service has its own launch JDK. JDT LS needs a full JDK 25 even when the project targets an older release.
2. Choose a compatible installation under **Build tools → Language services**. **Apply and restart** saves the pending changes and restarts the selected service for this folder. If the settings are already saved, choose **Restart service**. A running service can still be using the previous JDK until you restart it.
3. If dependencies are missing, select the affected **Build root**. Check the Wrapper, installation and JDK before starting a build. **Maven settings** opens the selected reactor. For Gradle, compare the launcher JDK with the JVM reported by the last import.
4. Save the build files, apply your choices and select **Reload**. Review the folder and confirm only when you trust its build scripts. Reloading can run project code, fetch dependencies and modify files.
5. If the Java classpath is still out of date, choose **Project → Reload Java project**. Wait for **Java model ready** and check the module and a cross-module reference. A failed import can leave the last successful model visible for inspection.

Use **Refresh** to read the current model without requesting a build. If the
project changed while you were reviewing a confirmation, select it again.

## JDK Manager {#jdk-manager}

Open **Find Action** and search for **JDK**. Choose **JDK: Open Manager**.
Changes are saved in the local user's `jdk` settings. Luma keeps them out
of remote settings synchronization and leaves the system `JAVA_HOME` alone.

### Choose an installation {#choose-a-jdk}

**Installed** lists JDKs by home directory, so two vendors or patch versions
of Java 21 can coexist. Check the version, architecture, source, path, and
project assignments before choosing a default. Use **Rescan** after adding
or updating a JDK outside Luma.

Use **Add JDK** for an installation outside the usual locations. Select
the directory containing `release`, `bin/java`, and `bin/javac`. On macOS
you can also select the enclosing `.jdk` bundle. Luma reads installation
metadata without running the candidate. Installations inside an open
project cannot be selected as local tools.

To remove an entry, first reassign the roles that use it and change the
default if necessary. Removing a JDK hides its registration. Its files stay
on disk. Add the same home again to bring it back.

### Assign project tools {#assign-java-tools}

In **Project**, select the local worktree. For example, you can compile
Java 8 code with JDK 17, start JDT LS with JDK 25, and run one application
with JDK 21. A missing home or an incompatible version appears next to the
affected choice.

| Choice                    | How Luma uses it                                                                                                                                         |
| ------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Project SDK               | Overrides the global default for this worktree.                                                                                                          |
| Module SDK                | Select an imported module or enter a relative folder such as `services/api`. Nested folders inherit the closest assignment.                              |
| Language level            | Sets the target of managed `javac` tasks. If the task already sets a conflicting release, correct the task or the binding.                               |
| Java compiler             | Selects the JDK for `javac`. An explicit project compiler also requests a forked compiler for Maven goals.                                               |
| Gradle JVM                | Selects the launcher JDK for Gradle import, tasks, processor discovery and Gradle runs in the Services tool window.                                      |
| Maven importer and runner | Choose separate JDKs for model import and goal execution. Sync again after a change.                                                                     |
| Maven toolchain           | Offers this JDK to toolchain-aware Maven plugins through a temporary user toolchains file. Clear the selection to use the regular Maven toolchains file. |
| JDT LS and Spring Tools   | Select a launch JDK for each installed service. Restart the affected language server to use the new VM.                                                  |
| Java task                 | Enter the full task label to override the runtime for one `java` task.                                                                                   |

The JDT LS launcher requires JDK 25. Current
[Spring Tools](https://github.com/spring-projects/spring-tools/wiki/Installation)
requires JDK 21 or newer. Selecting a runtime does not install the language
server. JDT LS accepts one JavaSE runtime mapping per major version. For
projects using different builds of the same major, compare the actual
imported VM with the selected home. The project view also shows the source
and target levels reported by JDT LS.

Use a direct `java` or `javac` command with separate arguments in a trusted
local task. The working directory determines the module. Explicit binary
paths, compound shell commands, shared projects, and remote tasks keep their
own execution settings. Maven and Gradle still control their own build
targets. JDK Manager does not edit POMs, build scripts, or Eclipse metadata.

### Install or update Temurin {#install-temurin}

Open **Download**, choose a Java version, and select **Check for updates**.
Luma requests the current platform's package from Eclipse Adoptium. Review
the version and size before choosing **Download and install**. The list of
available releases depends on the CPU and operating system.

Luma checks the download size and SHA-256 digest, extracts into a temporary
folder, and validates the JDK before publishing it under the Luma data
directory. Updates install alongside earlier versions. Select the new home
when you want to switch. Cancelling or retrying a failed download does not
remove an existing JDK.

## Java runtimes

Desktop packages include JDK 25 for the Eclipse Java language server (JDT LS).
Keep the JDK required by your application installed. You can open a Java 8
project without changing your shell's `JAVA_HOME`. Local Code Quality runs
separately on its own Java 21 runtime.

Install the Java extension, then open the folder with the top-level
`pom.xml` or `settings.gradle`. Luma detects installed JDKs in standard
system locations, `~/.jdks`, SDKMAN, asdf and mise, and from host variables
such as `JAVA_HOME`, `JAVA_8_HOME` and `JAVA_17_HOME`. It maps their versions
to JDT LS project runtimes. Your build still uses its own toolchain.

For a JDK in a custom location, open **Project Structure → Installed JDKs**
and choose **Add JDK…**. Select the installation containing `bin/java` and
`bin/javac`, or the `.jdk` bundle on macOS. Assign it to **Project SDK**
or **Modules → SDK**, then click **Apply**. Check the imported language
level and JVM against the [build settings](#assign-java-tools).

## Extension Install

Open the top-level `pom.xml` and press {#kb workspace::OpenProjectStructure}.
On **Project**, choose **Check JDK** if the launcher needs a full JDK 25.
Choose **Install Java extension** to download Java support. If the extension
is already installed and JDT LS hasn't registered, choose **Reload Java
extension**. Once the service is available, choose **Load Java project**.
You can start the import before opening a Java source file.

If Java is disabled or `jdtls` is excluded, **Java language settings…** opens
the corresponding setting. If you stopped services in this session, **Start
JDT LS** resumes Java for the selected root. Other stopped services and
other roots keep their previous state.

You can also manage the extension from {#action zed::Extensions}.

## Quick start and configuration

The Java extension may download JDT LS and its support tools on first use.
To pin the launcher for a folder, choose **Project Structure → Build tools
→ JDT LS**. An unavailable explicit selection needs to be corrected or
cleared. [Check the launch JDK](#recover-java-import) if startup fails.

With **Automatic** selected, Luma checks an existing personal
`lsp.jdtls.settings.java_home`, the desktop package, then installed JDKs.
Project files cannot set the launch JDK. For source builds,
[prepare the runtime](../development/code-quality-bundle.md#prepare) or
install a full JDK 25.

If you provide a custom `jdtls` launcher (`jdtls.bat` on Windows) on `PATH`,
make sure it honors `JAVA_HOME`. See [Configure Lombok](#java-annotation-processing)
for agent and compiler settings. Set `lombok_support` to `false` in user
settings to disable the extension's automatic agent support.

## Run a Java application {#run-a-java-application}

Open a trusted local project, wait for the Java import, and save your source.
Running an application can execute project code, build plugins and processors.

1. Open the Java file containing the main method. Use {#action java::RunMain}
   to run that file, even when a different configuration is selected. If the
   file has several entry points, choose a module and main class.
2. To keep a reusable configuration, choose **Run → Java Application…**.
   Enter a name and select the module, **Run JDK** and main class. Leave the
   JDK on **Use project settings** to follow your local run, module or project
   binding. Selecting a release saves the major version. If several JDKs
   match, set the configuration's local JDK in **Project Structure**.
3. Enter VM options and program arguments separately. For instance,
   `-Xmx512m` is a VM option. The program arguments `--name "Order service" ""`
   pass three arguments, including a final empty string. The JVM receives
   the values directly. A wildcard such as `*` stays literal.
4. Leave the working directory empty to use the module directory. Relative
   paths start at the project root. Use **Add variable** for non-sensitive
   values only. Saved configurations are project files.
5. Click **Save**. Press {#kb debugger::RunSelectedConfiguration} to run the
   selection. Use {#kb debugger::StopActiveExecution} to stop a running task.
   Choose **Current File** in the run toolbar to follow the active editor again.

Luma verifies the main class and builds its module before launching the JVM.
If the build fails, check the project diagnostics. When the same class occurs
in multiple modules, check the selected module and its production output.
If discovery is incomplete, open the main class and refresh.
A regular application run works without installing Java debug tools.

Open **Run** with {#kb terminal_panel::ShowRun}. Check the module and process ID,
then press `Enter` to send input to the selected console. With the run list
focused, {#kb terminal_panel::RestartSelectedRun} starts a fresh instance of that
configuration. Opening a class with the same name in another module does not
redirect the saved configuration. Use {#kb terminal_panel::StopSelectedRun}
to stop that instance.

## Debugging

Use **Java (JDT)** in a trusted, local, unshared workspace. Launching an
application or test can execute project code, build plugins, and processors.

1. Open a Java source file. Run `java::InstallJavaDebugTools` in **Find Action**
   and review the download prompt. Luma checks the Open VSX archives
   for Java Debug 0.60.1 and Test Runner for Java 0.47.0 and verifies each JAR.
2. Restart JDT LS and wait for project import. If you change the project JDK,
   build files, or classpath, wait for import to finish and refresh **Java Tests**.
3. Save your changes. Set a breakpoint in the gutter and run `java::DebugMain`.
   Select the module and main class if Luma finds several entry points.
   Press {#kb debugger::DebugSelectedConfiguration} to debug the configuration
   selected in the run toolbar. Enable **Stop on entry when debugging** in
   the configuration if you want to pause before the first breakpoint.

Use the debugger panel to inspect threads, stack frames, variables, and
watches. Edit a breakpoint to add a condition. Choose exception filters in
the debugger and use the debug console to evaluate an expression in the
selected frame. Evaluation can call methods and change application state.

To inspect just the first call inside a loop, place the caret on an executable
line and press {#kb editor::ToggleTemporaryBreakpoint}. Look for a clock in the
gutter. After the first hit, press {#kb debugger::Continue} to run the remaining
iterations. A stop on a different line leaves the clock in place.
See [Breakpoints](../debugger.md#breakpoints) for conditions and hit counts.

To enter the second call in `debit(base) + credit(base)`, pause on that line
and press {#kb debugger::SmartStepInto}. Choose `credit` with the arrow keys
and press `Enter`. Press {#kb debugger::StepOver} to see a local value after
an assignment. If you select a caller or open another file, press
{#kb debugger::ShowExecutionPoint} to return to the current instruction.
The console shows application output while the program runs.

After saving a change, run `java::HotCodeReplace` on an application you
launched from Luma. Luma asks JDT to rebuild and lists the classes the JVM
replaced. Restart the application if the JVM rejects the change.

To debug a JVM you started separately, run `java::AttachJavaDebugger`, select
the JDT project, and confirm the JDWP port on `127.0.0.1`. Check that the port
belongs to the application you intend to debug. Stopping the session detaches
from that JVM. Luma terminates its own launches when you stop them.

### Review the impact of a change

Run **Analyze Impact and Related Tests** on a method to follow direct and indirect callers in the imported project. Select a test to see its call path and use **Review in Java Tests** to confirm the module, class and method. A candidate may be a helper in test sources. Luma checks the method against test discovery before offering to run it. Dynamic dispatch and calls outside the project may be missing.

In Java Context, follow a source location to inspect its Spring beans, routes, configuration bindings or persistence mappings. Use `Backspace` to retrace a query or return to your original selection. Table names come from static mappings. Navigation does not open a database connection.

### Run Gradle tests

Open **Gradle Projects**, choose **Tests**, then select a test task, source set and class or method. Check the proposed filter before running it. If a class directory maps to multiple source sets, refresh the build model and resolve the ambiguity. Use the failure location to inspect the source, then return and rerun just the failed method. Results are tied to this invocation.

### Run and debug Maven tests

[Import the Maven reactor](#maven-projects), then open `java::ShowJavaTests`.
Expand a module, package, or class to see tests reported by JDT for JUnit 4,
JUnit 5, and TestNG. Choose **Run** or **Debug** for the selection. From a
saved Java test you can also use `java::RunJavaTests` or `java::DebugJavaTests`.

- Choose **Surefire** for unit tests or **Failsafe** for integration tests.
  For a module or an exact package, Failsafe selects names matching `IT*`,
  `*IT`, and `*ITCase`. Select a specific class or method for other naming
  conventions. Ambiguous test identities require a narrower or unique target.
- Luma checks the selected module's test classpath, compiles prerequisites
  with `-am test-compile`, and invokes `surefire:test` or
  `failsafe:integration-test failsafe:verify`. If your build needs additional
  lifecycle steps, run the full lifecycle in the Maven panel. Use the
  [Gradle test view](#run-gradle-tests) for Gradle builds.
- Open **Results** and press `Enter` on a failure to jump to its source.
  Check **Maven Console** if the build stops before producing results.
  Cancel an active run before starting another.
- Test debugging needs a single suspended fork whose listener Luma can verify
  on macOS or Linux. Ordinary test runs do not require a debugger port.

#### Rerun a failing parameter

When tests fail, **Results** starts with the failed cases. Use the filter
to show the rest of the run. Counts always cover the full run. The selected
case shows its duration and source link beside the tree, or below it in a
narrow pane. The hammer opens the Maven build output.

For example, suppose a JUnit Jupiter method runs with three inputs and only
the second fails. **Rerun failed invocations (1) · JUnit Platform** repeats
just that invocation. Luma matches the platform's unique IDs to the current
Surefire report, even when all three inputs have the same display name.

Luma runs Maven `test-compile`, then starts JUnit Platform with the module's
test classpath and selected JDK. The separate JVM does not use Surefire's
fork options. If the build supplies JVM arguments or system properties
through Surefire, choose **Rerun method · Surefire**. With focus in
**Results**, {#kb java::RerunJavaTests} repeats the full Maven selection
shown in the toolbar. A passing invocation alone never verifies the whole
method.

**Rerun failed methods** includes every invocation of each listed method.
You'll see this scope when individual IDs cannot be verified, including
after a debug run or a Failsafe run. Luma never widens an invocation retry
automatically. If the source, module, or runtime changed, save your work,
refresh discovery, and start a new run from **Tests**. An incomplete run
or a run where every case was skipped does not count as a pass.

### Reuse Java configurations

Open **Run → Java Application…** or choose **Edit Configurations…** from
the run selector. Select a configuration to edit it. To try other options
without changing the original, choose **Duplicate Configuration** and give
the copy a unique name.

A selected project configuration survives switching editor tabs and reopening
the saved workspace. Luma checks the original folder and definition before
launching. Reselect the configuration if another tool renamed or replaced it.
Variables that depend on the editor resolve against the current file and
selection at launch.

For a test or a local attachment, use **Save Configuration…** in **Java Tests**.
Select that configuration in the debugger to use it again. Keep credentials
out of saved configurations.

## Advanced Configuration/JDTLS initialization Options

JDTLS provides many configuration options that can be passed via the `initialize` LSP-request. The extension will pass the JSON-object from `lsp.jdtls.initialization_options` in your settings on to JDTLS. Please refer to the [JDTLS Configuration Wiki Page](https://github.com/eclipse-jdtls/eclipse.jdt.ls/wiki/Running-the-JAVA-LS-server-from-the-command-line#initialize-request) for the available options and values. Below is an example `settings.json` that would pass on the example configuration from the above wiki page to JDTLS:

```jsonc
{
  "lsp": {
    "jdtls": {
      "initialization_options": {
        // use this if your workspace folder is not the same as the java project root:
        "workspaceFolders": ["file:///home/snjeza/Project"],
        "settings": {
          "java": {
            "errors": {
              "incompleteClasspath": {
                "severity": "warning",
              },
            },
            "configuration": {
              "updateBuildConfiguration": "interactive",
              "maven": {
                "userSettings": null,
              },
            },
            "import": {
              "gradle": {
                "enabled": true,
              },
              "maven": {
                "enabled": true,
              },
              "exclusions": [
                "**/node_modules/**",
                "**/.metadata/**",
                "**/archetype-resources/**",
                "**/META-INF/maven/**",
                "/**/test/**",
              ],
            },
            "referencesCodeLens": {
              "enabled": false,
            },
            "signatureHelp": {
              "enabled": false,
            },
            "implementationCodeLens": "all",
            "format": {
              "enabled": true,
            },
            "saveActions": {
              "organizeImports": false,
            },
            "contentProvider": {
              "preferred": null,
            },
            "autobuild": {
              "enabled": false,
            },
            "completion": {
              "favoriteStaticMembers": [
                "org.junit.Assert.*",
                "org.junit.Assume.*",
                "org.junit.jupiter.api.Assertions.*",
                "org.junit.jupiter.api.Assumptions.*",
                "org.junit.jupiter.api.DynamicContainer.*",
                "org.junit.jupiter.api.DynamicTest.*",
              ],
              "importOrder": ["java", "javax", "com", "org"],
            },
          },
        },
      },
    },
  },
}
```

## See also

[Java extension repository](https://github.com/zed-extensions/java)
[Eclipse JDTLS Repo](https://github.com/eclipse-jdtls/eclipse.jdt.ls)
