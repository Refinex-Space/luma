---
title: Luma Java 开发操作手册
description: "按操作目标查找 Luma 的 20 项 Java 功能，涵盖项目导入、代码导航、调试测试、Spring、JVM、质量检查和智能体。"
---

# Luma Java 开发操作手册

刚打开工程？从[首次使用](#first-project)开始。想找某个按钮？打开[20 项功能速查](#quick-index)。

排查接口时，可以从 [URL 找到 Controller](#endpoints)，再看[谁注入了服务](#bean-graph)，最后[在断点处检查参数](#debug-tests)。

## 首次使用 {#first-project}

1. 在菜单栏选 **转到 → 命令面板…**，默认快捷键为 {#kb command_palette::Toggle}。执行 **扩展**（{#action zed::Extensions}），搜索并安装 **Java**。
2. 选择 **文件 → 打开…**（macOS）或 **文件 → 打开文件夹…**（Windows、Linux）。选择包含顶层 `pom.xml`、`settings.gradle` 或 `settings.gradle.kts` 的文件夹。普通 Java 项目选能包含全部包的上层文件夹。
3. 只信任你了解来源的项目。打开一份 `.java` 文件，等待 Java 语言服务器（JDT LS）完成导入。再按项目类型[同步 Maven](#maven) 或[导入 Gradle](#gradle)。
4. 在一个引用其他模块的类名上右键，选 **转到定义**。如果打开了正确模块中的声明，就可以开始跨模块导航。若项目使用 Spring，继续[连接 Spring Tools](#spring)。

> **运行前检查**　导入构建、启动应用和执行测试都可能运行项目中的脚本或插件。请在受信任的本地项目里操作。协作共享期间，部分 Java 工具会暂停。详见[项目信任](../worktree-trust.md)。

在 **经典** 布局中，左上角打开项目，右上角打开 Maven 和数据库，左下角打开终端、调试和代码质量面板。再点一次已选中的图标可以收起面板。窗口较窄时，切换左右面板会暂时隐藏另一侧，拉宽窗口后可以同时查看。

- **从路径切换文件**。底部状态栏左侧显示当前文件的路径。点目录查看子目录和文件，点文件名在项目树定位。长路径中间的 **…** 可以展开。右键点路径中的任一项可复制路径。项目诊断和语言服务器入口在状态栏右侧。
- **移动图标**。把工具窗口图标拖到左右两侧的上半区或下半区，或拖到其他图标前面。拖到标题栏或状态栏，可以在编辑区上方或下方添加一行工具。也可以右键点图标，选 **移动按钮**，再选四角、**顶部行** 或 **底部行**。右下角的扩展和设置是固定入口。
- **移动面板**。右键点图标，在可用的停靠方向中选择。例如，把 Maven 的按钮放到左下角，仍可让面板在右边打开。
- **恢复布局**。在右上角的 **布局** 菜单中选择 **重置工具按钮和 Maven 停靠位置**。关闭 **双侧工具栏** 可切回单侧布局。你单独指定的停靠方向优先。

下文用订单服务举例。`orders-api` 接收请求，`orders-core` 提供业务逻辑。把示例中的模块、类名和配置键换成你项目里的名称即可。

## 20 项功能速查 {#quick-index}

点击第一列跳到操作步骤。第二列给出中文界面的位置或搜索词，第三列是命令面板里的英文命令。右键菜单指**编辑器正文**里的菜单。

例如，要查依赖版本，在命令面板输入 `Maven`，选择 **打开依赖分析器**。英文界面可直接搜索 `dependency analyzer`。如果命令没出现，先点一下相关文件的正文，再打开命令面板。

| 想做什么                                   | 从哪里打开                                                     | 命令                                                      |
| ------------------------------------------ | -------------------------------------------------------------- | --------------------------------------------------------- |
| [01 确认工程和模块](#project)              | 打开 Java 文件后自动导入，在 JDK 管理器的「项目」里核对        | {#action jdk::OpenManager}                                |
| [02 同步 Maven、运行目标](#maven)          | 右侧工具栏的 **m** 图标，或搜「Maven 项目」                    | {#action Maven::ToggleFocus}                              |
| [03 选择和安装 JDK](#jdk)                  | 搜「JDK」「打开管理器」                                        | {#action jdk::OpenManager}                                |
| [04 查定义、实现和用法](#navigation)       | Java 符号右键 → 查找 Java 用法                                 | {#action java::FindUsages}                                |
| [05 看诊断并快速修复](#inspections)        | Java 右键 → Java 检查                                          | {#action java::OpenInspections}                           |
| [06 连接 Spring、找 Bean](#spring)         | 搜「选择 Spring 语言服务器」，随后在 Java 里右键 → Spring Bean | {#action spring::ShowSpringBeans}                         |
| [07 追踪依赖版本和引入路径](#dependencies) | Maven 面板 → 依赖分析器                                        | {#action Maven::OpenDependencyAnalyzer}                   |
| [08 预览和撤销重构](#refactoring)          | Java 右键 → Java 重构                                          | {#action java::Refactor}                                  |
| [09 调试和运行测试](#debug-tests)          | 搜「调试 Java 主类」或「打开 Java 测试」                       | {#action java::DebugMain} / {#action java::ShowJavaTests} |
| [10 管理 Spring Boot 服务](#dashboard)     | 搜「打开 Spring Boot 工作台」                                  | {#action spring::ShowBootDashboard}                       |
| [11 看 Bean 依赖图](#bean-graph)           | Java 右键 → Spring Bean 依赖图                                 | {#action spring::ShowSpringBeanGraph}                     |
| [12 按 URL 找 Controller](#endpoints)      | Java 右键 → REST 端点浏览器                                    | {#action spring::ShowSpringEndpoints}                     |
| [13 比较配置和 Profile](#configuration)    | Java 或应用配置文件右键 → Spring 配置                          | {#action spring::ShowSpringConfiguration}                 |
| [14 查看字节码和 JVM 数据](#jvm)           | Java 右键 → JVM 分析工作台                                     | {#action jvm::ShowJvmIntelligence}                        |
| [15 检查 Lombok 和生成代码](#processors)   | Java 右键 → Java 注解处理                                      | {#action java::ShowAnnotationProcessing}                  |
| [16 追踪实体和 SQL 映射](#persistence)     | Java 或 XML 右键 → Java 持久化映射                             | {#action java::ShowPersistence}                           |
| [17 导入 Gradle、执行任务](#gradle)        | 构建脚本右键 → Gradle 项目                                     | {#action gradle::ShowGradleProjects}                      |
| [18 追踪微服务调用](#services)             | Java 或应用配置文件右键 → 微服务浏览器                         | {#action spring::ShowMicroservices}                       |
| [19 汇总质量和安全报告](#quality)          | Java 检查 → 检查 → Java 质量与安全                             | {#action code_quality::ShowJavaQuality}                   |
| [20 给智能体提供 Java 上下文](#agent)      | 搜「显示 Java 上下文」                                         | {#action agent::ShowJavaContext}                          |

## 导入工程和配置工具链 {#project-setup}

### 01 确认模块、源码和依赖归属 {#project}

**入口** 在项目面板打开 Java 文件。JDT LS 会导入工程，普通 Java、Eclipse、Maven 和 Gradle 工程都从这里开始。

1. 在项目面板里找 `orders-api` 和 `orders-core`。只看到一个子模块时，重新打开顶层文件夹。
2. 在命令面板搜索 **JDK**，选择 **打开管理器**，切换到 **项目**。选中当前项目和模块，在 **已导入的 Java 模型** 一栏核对源码级别、编译目标和实际使用的 Java 虚拟机路径。
3. 想确认哪些模块互相依赖，可打开[Java 上下文](#agent)选 **模块** 或 **模块依赖**。想核对测试源码和资源文件夹，Maven 项目看 **有效 POM** 的构建目录，Gradle 项目看 **源集**。处理器输出见[第 15 项](#processors)。

若包名报错，检查源码根。例如 `src/main/java/com/example/Order.java` 的源码根通常是 `src/main/java`，包名是 `com.example`。修改构建文件后，等 JDT LS 确认重新加载，再用跨模块跳转复查。模块名可能与文件夹名不同。

### 02 同步 Maven 工程并运行测试 {#maven}

**入口** 打开含 `pom.xml` 的本地文件夹，点右侧工具栏的 **m**，或在命令面板搜 **Maven 项目**，选 **切换焦点**。在经典工作区，双侧工具栏默认打开项目树。旧版底部布局可点击项目列标题进入树形视图。

1. 选顶层项目，点 **导入 Maven 项目**。导入前，Luma 会分别列出发现的 POM。导入后按 Maven 聚合关系展开项目和子模块。右键点模块可以打开它的 POM，或查看 **有效 POM**。
2. 展开 **orders-api → 生命周期**。单击 `test` 或按空格把目标填入输入框，核对作用范围后点 **运行**。双击目标或在树中选中目标后按 Enter 会直接执行。选子模块会同时构建它所需的模块，选根项目会运行整个 Reactor。运行 `deploy` 可能发布构件。
3. 展开 **插件**，再展开插件名称。点击 **加载插件目标** 可让 Maven 查询完整的可用目标。展开 **依赖** 查看解析后的依赖树和作用域，点击箭头逐级查看传递依赖。双击依赖可在有对应解析路径时打开[依赖分析器](#dependencies)。**仓库** 列出有效模型中的仓库 ID 和导入时解析的本地仓库。
4. 在树顶的 **配置文件** 中勾选 Maven Profile 会触发同步。点击重置按钮可恢复单个 Profile 的默认激活条件。右键点 **配置文件** 可重置当前工程的所有 Profile。修改 POM 或工具链后，点工具栏的 **同步 Maven 项目**。
5. Maven 停靠在侧边时，底部 **构建** 面板显示最近一次同步或运行的结果、耗时和日志。点 **错误和警告** 筛选问题，点停止按钮取消运行。通过 {#action Maven::ToggleBuildPanel} 重新打开面板。右侧 **…** 仍可打开 **Maven 控制台** 或 **有效 POM**。树中用上下键选择，左右键折叠或展开，按 `/` 输入自定义目标。

点齿轮打开 **设置 → Maven**。默认 **仅外部更改** 会在首次导入后自动加载外部修改。在编辑器里修改 POM 后，点右上角的 Maven 图标保存并加载。选择 **所有更改** 会自动导入受信任的项目，保存后也会运行 Maven。选择 **手动** 可关闭自动加载。已有的 `auto_import: false` 保持手动模式。**跳过测试** 为目标添加 `-DskipTests`，不影响单独运行的 Java 测试。

- **Maven 环境**：自动模式依次查找项目 Wrapper、已配置的安装目录、`M2_HOME`、`MAVEN_HOME`、`PATH` 和可选的内置发行版。选择具体安装目录可固定版本。选择 **使用 Maven Wrapper** 后，缺少 Wrapper 会报错。**重新检测** 不运行脚本。项目 Shell 加载前，预览使用应用环境。
- **本地仓库**：优先使用手动重写的路径，然后依次检查 `.mvn/maven.config` 的 `maven.repo.local`、用户和全局 `settings.xml` 的 `localRepository`，最后使用 `~/.m2/repository`。取消 **重写** 可恢复自动解析。自定义脚本和环境变量可能改变实际路径，此时请手动指定。
- **项目配置**：预览按 Maven 3.9 每行一个参数的格式识别常用选项。使用已安装的 Maven 3 时，可关闭 **使用 .mvn/maven.config 中的设置**，这会改变多模块基准目录。使用 Wrapper、`jvm.config` 或核心扩展时，请保持开启。
- **构建和测试**：切换到项目标签页，可在 `.zed/settings.json` 单独设置线程数（如 `4`、`1C`、`1.5C`）、递归执行、失败策略、日志和测试选项。导入始终读取完整工程，单模块执行保留上游依赖。调试时不重试失败的测试。重置测试选项后继承 POM。
- **导入**：按需开启在线下载源码、Javadoc 或 `annotations` 分类构件。缺少附件不影响已导入的模型。**Maven 项目** 可恢复忽略或取消链接的目录，移除自定义发行版只会从列表中移除记录。

在项目面板或编辑器中右键点 `pom.xml`，打开 **Maven** 子菜单。可以同步所属工程、生成源代码、在线下载源代码和文档，或打开和创建 `settings.xml`、`toolchains.xml`。对根 POM 选择 **忽略项目** 可暂停导入并保留树节点，**取消链接 Maven 项目** 会隐藏该目录下的项目。再次右键点根 POM 可恢复。

**同步失败时** 检查工具栏的离线状态。若本地还没有所需构件，离线同步会失败。通过齿轮打开用户设置，检查 Wrapper、Maven 安装目录、`settings.xml` 和本地仓库。私服身份信息留在 Maven 设置中。详见 [Maven 设置](./java.md#maven-settings)。

### 03 为不同工具选择 JDK {#jdk}

**入口** 在命令面板搜 **JDK**，选 **打开管理器**。

1. 打开 **已安装**，点 **重新扫描**。没有找到指定版本时，点 **添加 JDK…**，选择含 `release`、`bin/java`、`bin/javac` 的安装目录。macOS 也可以选 `.jdk` 包。
2. 缺少所需版本时，可在 **下载** 中选 Temurin 版本，再点 **下载并安装**。
3. 在 **项目** 中选工程，先设置 **项目 SDK**，再为需要例外的模块设置 **模块 SDK**。修改语言服务器的 JDK 后重启相应服务。修改构建工具的 JDK 后重新同步。

| 遇到的问题                  | 优先核对的选项                                          |
| --------------------------- | ------------------------------------------------------- |
| 业务代码要求 Java 8 或 17   | 项目 SDK、模块 SDK 和构建文件的目标版本                 |
| 编辑器不能解析 Java         | JDT LS 使用 JDK 25，桌面安装包提供该运行时              |
| Spring 工具启动失败         | Spring Tools 使用 JDK 21 或更高版本                     |
| Maven 能导入却无法运行目标  | 分别检查 Maven 导入 JDK、Maven 运行 JDK 和 Maven 工具链 |
| Gradle 能启动但编译版本不对 | 区分 Gradle 构建 JVM 与源集使用的 Java 工具链           |

管理器不会更改系统 `JAVA_HOME`。移除登记也会保留磁盘上的 JDK。若设置和已导入模型不同，检查构建脚本或父 POM 指定的版本。

## 查代码、修问题和运行应用 {#daily-work}

### 04 查找定义、实现、调用方和用法 {#navigation}

**入口** 打开 Java 文件，右键点击类名、接口名或方法名。以 `OrderService.submit` 为例，按你要回答的问题选择操作。

| 你要找什么                     | 操作                                                                                |
| ------------------------------ | ----------------------------------------------------------------------------------- |
| 方法声明在哪里                 | 在调用处选 **转到定义**，或执行 {#action editor::GoToDefinition}                    |
| 哪些类实现了接口               | 在接口名上选 **转到实现**，或执行 {#action editor::GoToImplementation}              |
| 修改方法会影响哪些位置         | 在声明上选 **查找 Java 用法**。底部 **Java 用法** 面板可切换 **项目** 和 **依赖库** |
| 哪个方法调用了它，它又调用了谁 | 在方法名上选 **显示传入调用** 或 **显示传出调用**                                   |
| 一个类继承自谁，有哪些子类     | 在类型名上选 **查看父类型** 或 **查看子类型**                                       |
| 只记得类名                     | 在命令面板执行 {#action project_symbols::Toggle}，再输入类名                        |

默认情况下，JDT LS 提供的用法计数显示在声明行末尾。点击计数会重新查询：只有一处时直接跳转，多处时在弹窗中选择。按 ↑ 或 ↓ 选择，Enter 跳转，Esc 返回编辑器。可在设置中搜索 **Code Lens**，选择 `off` 关闭提示。

在用法面板中选中一行，按 Enter 打开对应文件。**查找 Java 用法** 排除声明本身，**查找所有引用** 可能包含声明。若你已替换原符号或重启了 JDT LS，请重新发起查找。

跳转到第三方类时，已关联的源码会在只读标签页中打开。看不到源码时，检查该版本的源码 JAR，或确认所选 JDK 带有 `src.zip`。

### 05 从实时诊断进入快速修复 {#inspections}

**入口** 在 Java 文件里右键选 **Java 检查**，或从底部 **代码质量** 面板切到 **Java**。

1. 选 **当前文件**，用 **筛选** 限定来源或级别。选中一条问题，按空格看证据，按 Enter 跳到源码。
2. 例如，选中一条未使用的导入，点 **预览快速修复**。核对将删除的行，再决定是否应用。若没有合适的修复，点 **编辑器操作** 查看当前位置的其他建议。
3. 要一起整理已打开文件的导入，执行 {#action java::PreviewOrganizeImports}。检查每个文件的差异，应用后再保存。需要检查整个工程时执行 {#action java::InspectProject}。

同一问题可能同时有 JDT LS 和 SonarLint 两份证据。未使用提示可能漏掉反射、注入或框架回调，删除方法前建议再[查引用](#navigation)。要查看构建产生的检查报告，转到[第 19 项](#quality)。

### 06 连接 Spring Tools 并定位 Bean {#spring}

**入口** 在命令面板搜 **选择 Spring 语言服务器**。如果已配置，直接打开 Spring 模块中的 Java 文件，在编辑器里右键选 **Spring Bean**。

首次配置时按下面的步骤操作。

1. 从可信来源获取 [Spring Boot Tools](https://open-vsx.org/extension/VMware/vscode-spring-boot) 发行包。将解压后的 `language-server` 文件夹放到工程目录之外，保留可执行 JAR 旁的 `lib` 文件夹。
2. 在 **JDK 管理器 → 项目** 为 **Spring Tools** 选择 JDK 21 或更高版本。
3. 执行 {#action spring::SelectSpringLanguageServer}，选择 `spring-boot-language-server-…-exec.jar`。选择文件即允许 Luma 在受信任的 Spring 项目中运行它。
4. 等待索引完成。打开 **Spring Bean**，输入 `OrderService` 或 Bean 名称，选择匹配项进入源码。

要从构造器参数或字段找实现，把光标放在注入点，选 **跳转到 Spring Bean**。反过来，从 Bean 定义选 **查找 Spring 注入点**。出现多个候选时，用[依赖图](#bean-graph)比较限定符和生效条件。

如果右键没有 Spring 入口，先确认主代码的类路径中包含 Spring 依赖。仅测试代码依赖 Spring 时，主代码可能没有该入口。重新导入后仍无响应，可执行 {#action spring::RestartSpringLanguageServer}。

### 07 查 Maven 依赖是被谁引入的 {#dependencies}

**入口** [导入 Maven 项目](#maven)后，选中要排查的模块，打开 **依赖分析器**。

1. 以 `spring-web` 为例，按 `/` 输入构件名，按 Enter 展开命中路径。看 **上游** 找到引入者，看 **下游** 确认它还带入哪些依赖。
2. 打开 **冲突**，对照 Maven 最终选中的版本和被省略的路径。查看版本来自当前 POM、父 POM 还是 BOM。存在声明位置时，点对应的文件和行号。
3. 点 **查看本地构件** 浏览包和类。选中一个类后，用 **打开源码** 查看已下载的源码，或点 **查找项目引用** 核对实际使用。
4. 需要编译证据时再点 **编译并分析**。这会对整个 Maven 多模块构建执行 `test-compile` 和 `dependency:analyze-only`，可能运行插件和注解处理器。

**疑似未用** 的依赖仍可能被反射、服务加载器或框架使用。项目引用不可用时，检查导入状态和本地构件版本。详见[依赖分析说明](./java.md#maven-dependency-analyzer)。

### 08 预览跨文件重构并撤销 {#refactoring}

**入口** 在手写 Java 源码中右键选 **Java 重构**。要提取方法，先选中语句块。要改签名，先选中方法名。可用操作取决于当前选择和 JDT LS 提供的能力。

以把 `submit` 重命名为 `placeOrder` 为例。

1. 把光标放在声明的 `submit` 上，执行 {#action editor::Rename}。输入 `placeOrder` 并按 Enter。
2. 在预览中逐个查看受影响的文件和模块。核对接口、实现和调用处，特别留意其他类里的同名方法。框架字符串、XML 或配置中的引用还需单独检查。
3. 确认后点 **应用并保存**，再运行受影响模块的测试。发现范围不对时按 Escape 取消。预览期间文件发生变化时，重新生成预览。
4. 如果刚刚保存的重构需要撤回，执行 {#action java::UndoRefactoring}，检查反向差异后点 **撤销并保存**。此操作针对本次项目会话里最近一次成功的重构，后续编辑可能让它失效。

### 09 在断点处调试，运行单个测试 {#debug-tests}

**入口** 打开 Java 源文件，执行 {#action java::InstallJavaDebugTools}。首次安装时确认下载。安装后执行 {#action editor::RestartLanguageServer}，等 JDT LS 重新导入。

**调试主类**

1. 保存代码，点击 `OrderService.submit` 方法体左侧的行号边栏设置断点。执行 **调试 Java 主类**，按提示选模块和主类。
2. 触发一次会执行该方法的操作。命中断点后，在调试面板选择线程和栈帧，查看局部变量、监视表达式和调用栈。调试控制台中的表达式可能调用方法并改变程序状态。
3. 修改并保存后，可对 Luma 启动的应用尝试 {#action java::HotCodeReplace}。JVM 拒绝热替换时重新启动应用。

若进程由你在外部启动，并已启用本地 JDWP 调试，执行 {#action java::AttachJavaDebugger}。核实进程和 `127.0.0.1` 上的调试端口再确认。停止附加会话只会断开调试器。

**运行 Maven 测试**

1. 确认 Maven 已同步，执行 **打开 Java 测试**。在 **Java 调试与测试** 中按模块、包、类展开 JUnit 4、JUnit 5 或 TestNG 测试。
2. 选 `OrderServiceTest` 下的一个方法，选 Surefire 运行单元测试，或选 Failsafe 运行集成测试。点 **运行** 或 **调试**。在已保存的测试文件中也可执行 {#action java::RunJavaTests} 或 {#action java::DebugJavaTests}。
3. 到 **结果** 打开失败位置，修复后点 **重跑失败测试**。没有测试结果时，先检查 **Maven 控制台** 是否在编译阶段失败。

经常运行同一组测试时，点 **保存到 debug.json**，下次从调试器选择已保存的配置。测试调试需要一个可验证的挂起测试进程，目前适用于 macOS 和 Linux。Gradle 测试请从[任务列表](#gradle)运行。

## 运行和排查 Spring 服务 {#spring-workflows}

### 10 管理多个 Spring Boot 服务 {#dashboard}

**入口** [连接 Spring Tools](#spring)后，打开项目中的 Java 文件，执行 **打开 Spring Boot 工作台**。

1. 从列表中选主类。直接按 Java 模块类路径启动时选 **Java**。依赖构建插件启动逻辑时，选 **Maven** 或 **Gradle**，分别使用 `spring-boot:run` 或 `bootRun`。
2. 选择运行 JDK，填写 **激活的 Spring Profile**。多个名称用逗号分隔，例如 `dev,local`。工作目录使用项目内的相对路径。端口留空会沿用应用配置，填 `0` 请求空闲端口。
3. JVM 参数和程序参数分别使用 JSON 字符串数组，例如 `["-Xmx512m"]` 和 `["--spring.application.name=orders"]`。环境变量每行一个，单独填写名称可继承其值。保存配置后，临时填写的环境变量值不会随配置保存。
4. 点 **运行** 或 **调试**，在 **日志** 核对启动结果。再选择另一个服务启动。要同时运行同一应用的两个实例，先换名称另存，再指定不同端口。点 **停止** 只结束选中的实例。

在 macOS 或 Linux 上，应用已开放本机 HTTP 健康端点时，可选监听端口，点 **检查健康状态**，核对地址后确认一次请求。默认路径是 `/actuator/health`。未开放或需要认证时，检查可能失败，请结合日志判断服务状态。

### 11 用依赖图核对 Bean 候选 {#bean-graph}

**入口** 把光标放到 Bean 声明、注入点或 `@Bean` 方法名上，右键选 **Spring Bean 依赖图**。

1. 按 `/` 搜索 `OrderService`。选中目标后，从消费方沿箭头查看依赖项，反方向看谁使用它。点击邻接节点可切换查看中心。
2. 在 **注入点** 中，点击候选名称打开定义，点击文件和行号打开注入位置。多实现时查看 `@Qualifier`、`@Primary` 与候选选择原因。
3. 打开 **试算条件**，输入 `dev,local` 或 `feature.enabled=true`，点 **应用**。比较哪些候选变为可用、被排除或仍不确定。点 **重置** 结束试算。
4. 选 **循环依赖** 查看返回路径。可能的环包含推测关系，延迟注入也会影响实际启动行为。需要结合启动日志确认。

试算只影响当前视图。图里的强匹配表示静态证据较充分，运行时装配还可能受其他条件影响。

### 12 从请求地址定位 Controller {#endpoints}

**入口** 在 Java 文件里右键选 **REST 端点浏览器**。也可以把光标放在处理方法或映射注解上再打开，直接查看相关路由。

1. 按 `/` 输入 `GET /orders/42`。如果项目声明的是 `/orders/{id}`，可以用具体的订单号查找。结果过多时再加上控制器名 `OrderController`。
2. 选中路由，按 Enter 打开处理方法，按 Shift+Enter 打开映射声明。声明可能在另一个模块的接口上。
3. 若出现两条同路径结果，检查 HTTP 方法、查询参数、请求头和媒体类型。例如要求 `view=compact` 与 `view=details` 的两个方法可以共用同一路径。

搜索不会发送 HTTP 请求。浏览器展示可解析的 Spring MVC 和 WebFlux 映射。动态注册的路由需要在实际应用中确认。

### 13 对比 Profile 并追踪配置来源 {#configuration}

**入口** 打开并保存 `application.yml`、`application.yaml`、`application.properties` 或 Profile 对应文件，在编辑器里右键选 **Spring 配置**。

1. 在配置键上悬停查看类型、说明、默认值和来源。输入属性名前缀可查看补全。在键上选 **转到定义**，查看关联的 Java 字段或 `@Value`。从 Java 声明也可以回查配置。
2. 假设 `orders.client.timeout` 在本地和生产环境表现不同。打开 **Spring 配置**，选实际使用该库的应用。在 A、B 两列分别选择 `dev` 和 `prod`，再选 **有差异**。
3. 搜索该键。每列第一条来源优先级最高。点击文件行号核对声明，点击 **Java 绑定** 核对读取方。
4. 用 **在 B 中模拟** 查看环境变量名对覆盖顺序的影响。试算仅使用变量名，不读取或写入系统环境变量。

配置视图隐藏应用实际值。外部配置中心可能提供其他覆盖项。Maven 的 Profile 影响构建，Spring 的 Profile 影响应用配置，调整一处不会同步切换另一处。

## 查看编译产物、持久化映射和服务调用 {#inspect-project}

### 14 查看字节码和 JVM 转储 {#jvm}

**入口** 在 Java 文件里右键选 **JVM 分析工作台**。如果手头已有文件，在工作台选 **文件 → 打开文件…**。

1. **查看编译结果**。先保存并编译模块，再将光标放在要检查的类中打开工作台。查看类版本、方法、字段和常量池。读取 Class 文件需要 JDK 24 或更高版本。
2. **从指令回到源码**。在 **字节码** 中选带行号的指令，点 **打开源码**。如果源码已变更，重新编译后点 **重新分析**。缺少行号表时无法精确跳转。
3. **排查运行问题**。选择项目内已有的未压缩 HotSpot `.hprof` 查看对象直方图，选 `.tdump` 查看线程状态，或选已结束录制的 `.jfr` 查看事件和 GC 停顿。转储可能含业务数据，请放在本地受控且不提交到版本库的位置。

如需查看运行中的 JVM，选 **运行时 → 列出本机 JVM…**。先确认是否列出当前账号的进程，再核对目标并单独批准本次附加。仅查看现有文件时不必附加进程。详见 [JVM 工具及文件限制](./java.md#jvm-intelligence)。

### 15 检查注解处理与生成源码 {#processors}

**入口** 保存 Java 文件，右键选 **Java 注解处理**。Maven 项目先同步。Gradle 项目可点 **从 Gradle 导入**，确认后读取编译任务的处理器配置。

1. 选 **处理器**，核对当前模块和源集使用的处理器路径、版本及编译 JDK。选 **生成源码根目录** 查看输出位置。列表里有处理器只能说明发现了配置。
2. 打开使用 **Lombok** 的声明类，选 **生成的成员**，从 getter 回到字段，从 builder 回到注解。并非每个生成成员都有单独的 Java 源文件。
3. 使用 **MapStruct** 时先构建模块。将光标放在 Mapper 接口或方法上，打开报告，选择 **生成的实现**，沿链接查看实现类。
4. 没有预期结果时，检查诊断和构建日志。修改处理器版本后做一次干净构建，再刷新报告。编译能通过但编辑器看不到 Lombok 成员时，检查 [Lombok 语言服务器配置](./java.md#configure-lombok)。

Luma 会保护已确认的生成源码。请改原始声明并重新生成，避免改动在下次构建时丢失。

### 16 查实体关系与 SQL 映射 {#persistence}

**入口** 保存 Java 或 XML 文件，右键选 **Java 持久化映射**。等待模块导入完成。持久化读取器需要 JDK 25 或更高版本，无需连接数据库即可查看映射。

- **JPA 和 Hibernate**　搜索 `Order`，选 **实体** 查看表，选 **属性** 核对列，选 **实体关系** 找关联类型、连接列或 `mappedBy`。有 XML 覆盖时，也要查看映射文件。
- **Spring Data**　在 **数据访问接口** 中选择 `OrderRepository`，沿关联位置打开实体。选择 **派生查询** 核对方法名中的属性路径。JPQL 使用实体名和属性名，原生 SQL 使用数据库标识符。
- **MyBatis**　把光标放在 `OrderMapper.findById` 上，执行 {#action java::GoToPersistenceMapping}。在 XML 的语句 ID 上执行同一命令可反向跳转。选择 **映射语句** 看只读 SQL 预览，再用 **参数** 和 **结果映射** 核对字段。

当多个位置同名时，按模块和 **关联位置** 选择。动态 SQL 的实际内容取决于运行参数。若数据库面板已有可用的结构缓存，可[对照已缓存的表和列](../database.md#java-mapping-cache)，此操作不会执行 SQL。

### 17 查看 Gradle 依赖和任务 {#gradle}

**入口** 打开含 `settings.gradle` 或 `settings.gradle.kts` 的顶层文件夹。在构建脚本或 `libs.versions.toml` 里右键选 **Gradle 项目**。同时打开多个工程时，先聚焦目标工程里的文件。

1. 点 **导入 Gradle 项目**，核对构建根目录和启动程序再确认。优先使用完整的 Wrapper。离线解析模型时，Wrapper 仍可能需要下载 Gradle 发行包，构建脚本也会执行。
2. 打开 **构建配置** 核对 Gradle 版本和启动 JVM。选 **模块** 限定子项目，再看 **源集** 中的 Java 目录、资源目录、输出和编译工具链。
3. 选 **版本目录** 查别名。要确认最终使用的版本，进入 **依赖**，搜索 `CONFLICT_RESOLUTION`，对照请求版本、选中版本和选择原因。编译、测试和运行时可能得到不同结果。
4. 打开 **任务**，按 `/` 搜索，例如 `:orders-api:test`。选中项目实际列出的任务，按 Enter 核对并运行。按 Escape 请求取消，等任务停止后再重试。已经写入的文件不会自动回滚。

若显示导入不完整，先核对 Wrapper、Gradle 构建 JVM 和本地依赖缓存，处理后点 **刷新 Gradle 项目**。参见 [Gradle 版本选择](./java.md#gradle-version-and-jvm)。

### 18 追踪微服务调用 {#services}

**入口** 在已保存的 Spring Java 文件或应用配置中右键选 **微服务浏览器**。需要先[连接 Spring Tools](#spring)。

1. 例如排查订单服务向库存服务的调用。搜索 `inventory`，按模块、类别和来源缩小范围。在 Feign 结果中查看调用方、客户端接口、HTTP 方法和路径。
2. 按 Enter 打开当前来源，按 Shift+Enter 打开唯一关联位置。有多个候选时，从列表里选目标 Controller。若客户端配置了直连地址，服务名不能证明实际经过了注册中心。
3. 选择 Gateway 路由，核对路由 ID、路径匹配条件和目标服务。过滤器可能改写路径。应用不同的 Spring Profile 复查候选，不会切换正在运行的服务。
4. 在 **服务发现** 和 **配置来源** 查看项目声明。要查看本机注册信息，选择符合条件的服务或调用，再选 Consul 或 Nacos。填入本机端口，点 **仅读取一次** 并核对授权提示。

每次确认只允许一次本机回环读取，快照保留 60 秒。结果为空也可能是权限或命名空间限制。源码中的关联、配置声明和注册快照分别代表不同的证据。

## 汇总问题并使用智能体 {#quality-and-agent}

### 19 汇总本地检查和构建报告 {#quality}

**入口** 从 **Java 检查 → 检查 → Java 质量与安全** 进入，或在命令面板搜 **打开 Java 质量与安全检查**。只想修复当前编辑器的编译错误，请先看[第 05 项](#inspections)。

1. 点 **扫描**，查看已发布的 JDT LS 诊断、本地 SonarLint 结果、敏感字面量候选和已有构建报告。检查覆盖提示，确认是否有跳过的文件。
2. 缺少报告时，先用项目现有流程生成报告。点 **导入报告…**，在项目内选择文件。支持 SpotBugs XML、PMD XML 或 JSON、Checkstyle XML 和 OWASP Dependency-Check 1.1 JSON。可以连续导入多份。
3. 搜索文件名、模块、规则或构件坐标，按来源、级别和类别筛选。选中合并项，比较各个工具的原始级别、位置和建议。依赖问题结合[实际选中版本](#dependencies)复核。
4. 修改源码或依赖后，重新生成相关报告并点 **刷新**。要保存结果，点 **导出脱敏摘要…**，选择新文件。导出包含被筛选隐藏的分组，分享前仍需检查相对路径和构件名。

静态风险提示需要人工复核。扫描不会自动运行 Maven 质量插件、更新漏洞库或上传源码。要调整报告位置或某条规则，参见[质量检查设置](../code-quality.md#java-quality-review)。

### 20 给智能体添加 Java 上下文 {#agent}

**入口** 在已保存的 Java 方法名上放置光标，执行 **显示 Java 上下文**。准备追加到草稿时，请打开可编辑的智能体会话，保留原有输入。

1. 在顶部选择 **符号影响**，检查文件和光标位置，点 **查询**。查配置时改选 **属性用法** 并输入键名。查依赖时选 **依赖树** 并输入 `org.springframework:spring-web`。
2. 从结果列表选择一条记录，检查模块、路径、来源和可信度。结果较多时，用页码旁的箭头翻页。打开源码链接确认位置。存在 **证据缺口** 时，先核对服务是否就绪、范围是否正确。源码变化后重新查询。
3. 点 **添加到智能体草稿**。已有输入保留，新增的 JSON 可以展开检查。你可以补充“请根据这条记录列出需要回归的模块和测试”，检查后再发送。终端或只读会话不接收草稿。
4. 使用 Luma 原生智能体时，也可在允许 `java_context` 工具的会话中直接提问。需要审批时，核对操作和工作树路径。重构仍要回到[重构预览](#refactoring)确认。

| 可以直接问                                  | 手动复查时选                            |
| ------------------------------------------- | --------------------------------------- |
| 谁注入了 `orderService`？还有哪些候选实现？ | Spring Bean、注入点、Spring Bean 依赖图 |
| 修改 `submit` 会影响哪些模块？              | 符号影响、调用层次、重构影响            |
| `spring-web` 是谁引入的？                   | 依赖树、依赖影响                        |
| `orders.client.timeout` 由哪个类读取？      | 属性用法                                |
| 修改 `Order` 会影响哪些接口和 SQL 映射？    | 实体影响                                |

**连接外部客户端**

在 macOS 和 Linux 上，按 [MCP 接入指南](https://github.com/Refinex-Space/luma/blob/develop/tooling/java_context/MCP.md)注册本机适配器。适用于 Codex CLI、Claude Code 和 OpenCode。

在 **Java 上下文 → MCP** 选择 **通过 MCP 共享 Java 上下文…**，确认后将一次性编号提供给目标客户端。90 秒内发起连接，仅批准你刚启动的客户端。一次连接限一个工作树，最长 10 分钟。用完后选 **停止共享 Java 上下文**。外部客户端可能将已授权的记录发给它的模型服务商。

## 找不到命令或结果时 {#troubleshooting}

| 现象                             | 先检查这里                                                                                                |
| -------------------------------- | --------------------------------------------------------------------------------------------------------- |
| 找不到 Java 右键菜单             | 打开单个 Java 源文件，点击编辑器正文，确认已安装 Java 扩展。再从 **转到 → 命令面板…** 搜索                |
| 只能跳转当前模块                 | 从顶层工程重新打开，检查模块导入和依赖。必要时执行 {#action dev::OpenLanguageServerLogs} 查看 JDT LS 日志 |
| Maven 能构建，编辑器仍报错       | 比较 Maven 运行 JDK、项目 SDK 和导入模型，允许 JDT LS 重新加载变更                                        |
| 看不到 Spring Bean、路由或启动类 | 检查主模块类路径、Spring Tools 的 JAR 与相邻 `lib`、启动 JDK。保存文件后刷新                              |
| 预览显示过期或无法打开位置       | 保存有关文件，等待重新索引，再从原符号发起查询。不要按旧行号直接修改                                      |
| 无法查询或添加智能体草稿         | 核对目录信任、共享状态、项目的 AI 设置、文件可见性和工具权限。已添加的草稿需自行核对或删除                |

更多说明见 [Java 配置参考](./java.md)、[调试器](../debugger.md)、[代码质量](../code-quality.md)和[智能体工具权限](../ai/tool-permissions.md)。
