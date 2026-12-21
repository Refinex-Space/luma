import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import com.sun.source.tree.ClassTree;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.LineMap;
import com.sun.source.tree.MemberSelectTree;
import com.sun.source.tree.MethodInvocationTree;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.Tree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TreePath;
import com.sun.source.util.TreePathScanner;
import com.sun.source.util.Trees;

import javax.lang.model.SourceVersion;
import javax.lang.model.element.AnnotationMirror;
import javax.lang.model.element.AnnotationValue;
import javax.lang.model.element.Element;
import javax.lang.model.element.ElementKind;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.type.DeclaredType;
import javax.lang.model.type.TypeKind;
import javax.lang.model.util.ElementFilter;
import javax.lang.model.util.Elements;
import javax.tools.Diagnostic;
import javax.tools.JavaFileObject;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.io.OutputStreamWriter;
import java.io.PrintStream;
import java.io.Writer;
import java.net.URI;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import java.util.regex.Pattern;

import static java.nio.charset.StandardCharsets.UTF_8;

/**
 * 只接受模块可见的源码快照，以 javac 的声明和调用符号提取 Spring Cloud 静态候选。
 *
 * @author refinex
 */
public final class CloudReader {
    /**
     * 缺失的目标或路径需要和空字符串区分，尤其是无法安全展示的配置值。
     */
    private static final Gson JSON = new GsonBuilder().serializeNulls().create();

    /**
     * 服务标识允许通过属性占位符覆盖，默认值也必须符合服务名规则。
     */
    private static final Pattern SERVICE = Pattern.compile(
            "\\$\\{([a-zA-Z0-9_.-]{1,128})(?::([a-zA-Z0-9.-]{1,128}))?}"
    );

    /**
     * 与配置读取器一致，仅允许指向服务名称的本地属性。
     */
    private static final Pattern SERVICE_PROPERTY = Pattern.compile(
            "(?:[a-z][a-z0-9]{0,47}\\.){1,6}service(?:id|name|\\.name)?"
    );

    /**
     * 宽松绑定会忽略连字符及下划线，必须在规范化后的属性键上排除受限命名空间。
     */
    private static final Pattern PRIVATE_PROPERTY = Pattern.compile(
            "(?:^|\\.)(?:pass|pem|dsn|user|host|url|ip|env)\\."
    );

    /**
     * 消除路径变量括号和连接符对敏感词及不透明长标识的遮蔽。
     */
    private static final Pattern SEPARATORS = Pattern.compile("[^a-z0-9]+");

    /**
     * 在折叠大小写和连接符后检查敏感字段，避免掩码遗漏变体。
     */
    private static final Pattern SENSITIVE = Pattern.compile(
            "secret|password|passwd|pwd|passphrase|credential|token|cookie|auth|apikey|"
                    + "accesskey|privatekey|signingkey|keystore|bearer|signature|passcode|"
                    + "connectionstring|datasource|jdbc|localhost|username|accessid|encryption|"
                    + "(?:key|pin|jwt|salt)$|^(?:akia|asia|ghp|gho|ghu|ghs|ghr|githubpat|"
                    + "sklive|skproj|xox[baprs])"
    );

    /**
     * 检查带有分隔符的原始片段，包含短前缀或单独的凭据类型也不能传入索引。
     */
    private static final Pattern PRIVATE_PART = Pattern.compile(
            "(?:^|[^a-z0-9])(?:sk[-_]|akia|asia|gh[pousr]|github[-_]?pat|xox[baprs]|"
                    + "(?:key|pin|pass|jwt|pem|dsn|salt)(?:$|[^a-z0-9]))"
    );

    /**
     * 只允许路径和简单变量，排除协议、用户信息、查询串、表达式和矩阵参数。
     */
    private static final Pattern PATH = Pattern.compile("[a-zA-Z0-9._~/{}-]{0,511}");

    /**
     * 客户端声明的身份必须来自框架契约。
     */
    private static final String FEIGN = "org.springframework.cloud.openfeign.FeignClient";

    /**
     * 通过服务分发请求的客户端或注入点。
     */
    private static final String BALANCED = "org.springframework.cloud.client.loadbalancer.LoadBalanced";

    /**
     * 作用域只表示可刷新声明，不表示发生过刷新。
     */
    private static final String REFRESH = "org.springframework.cloud.context.config.annotation.RefreshScope";

    /**
     * 显式启用服务发现也不代表服务已注册。
     */
    private static final String DISCOVERY = "org.springframework.cloud.client.discovery.EnableDiscoveryClient";

    /**
     * 用于定位 Feign 扫描入口，不执行客户端注册。
     */
    private static final String ENABLE = "org.springframework.cloud.openfeign.EnableFeignClients";

    /**
     * 真实 MVC 注解从 Spring Tools 发行版解析。
     */
    private static final String WEB = "org.springframework.web.bind.annotation.";

    /**
     * Spring Tools 未附带 Cloud 和 Feign。只把公共注解的成员签名提供给 javac，
     * 保留导入、遮蔽、常量折叠和类型检查，不加载工程依赖或实现类。
     */
    private static final Map<String, String> CONTRACTS = Map.of(
            FEIGN, """
                    String name() default "";
                    String value() default "";
                    String contextId() default "";
                    String url() default "";
                    String path() default "";
                    String[] qualifiers() default {};
                    boolean dismiss404() default false;
                    Class<?>[] configuration() default {};
                    Class<?> fallback() default void.class;
                    Class<?> fallbackFactory() default void.class;
                    boolean primary() default true;
                    """,
            ENABLE, """
                    String[] value() default {};
                    String[] basePackages() default {};
                    Class<?>[] basePackageClasses() default {};
                    Class<?>[] defaultConfiguration() default {};
                    Class<?>[] clients() default {};
                    """,
            DISCOVERY, "boolean autoRegister() default true;",
            REFRESH, """
                    org.springframework.context.annotation.ScopedProxyMode proxyMode()
                        default org.springframework.context.annotation.ScopedProxyMode.TARGET_CLASS;
                    """,
            BALANCED, "",
            "feign.FeignIgnore", ""
    );

    /**
     * 跨模块单次响应的最大事实数，避免同一接口的调用点耗尽宿主内存。
     */
    private static final int LIMIT = 4096;

    /**
     * 单次请求共享的已脱敏结果，禁止序列化语法树和编译器诊断。
     */
    private final List<Fact> facts = new ArrayList<>();

    /**
     * 缺失契约、无效表达式、超限以及无法安全定位的事实数。
     */
    private int omitted;

    /**
     * 每个进程只读取一次输入，不保留其他工作树的声明。
     */
    private CloudReader() {
    }

    /**
     * 文件编号与内容完全由宿主提供，不接受磁盘路径。
     *
     * @param id 请求内唯一文件编号
     * @param name Java 文件叶名
     * @param content 当前源码文本
     * @author refinex
     */
    private record Source(int id, String name, String content) {
    }

    /**
     * 模块的分析边界由导入模型确定。
     *
     * @param own 当前模块负责的声明和调用点
     * @param visible 额外包含依赖源码的可见文件全集
     * @author refinex
     */
    private record Group(Set<Integer> own, Set<Integer> visible) {
    }

    /**
     * 单次请求在不同编译任务间只复用原始快照。
     *
     * @param files 本轮允许访问的源码
     * @param groups 相互隔离的生产模块
     * @author refinex
     */
    private record Request(List<Source> files, List<Group> groups) {
    }

    /**
     * 只传回供宿主反查的编号和坐标。
     *
     * @param id 快照编号
     * @param range UTF-16 零基半开区间
     * @author refinex
     */
    private record Site(int id, Map<String, Map<String, Long>> range) {
    }

    /**
     * 客户端、方法和实际调用点具有各自的源码位置。
     *
     * @param kind 语义种类
     * @param owner 声明类或调用方的全限定名称
     * @param method 客户端方法、调用方方法或注解所在方法
     * @param service 服务名或未解析的安全属性占位符
     * @param contextId 客户端显式配置标识，未指定时为 null，受限时为空串
     * @param fixedUrl 是否声明了直连地址，不输出地址本身
     * @param verb 解析后的 HTTP 方法
     * @param path 经筛选的路径，方法映射包括客户端前缀
     * @param site 本条事实的源码位置
     * @param client 映射或调用对应的客户端声明
     * @param mapping 调用对应的实际方法注解，可能位于父接口
     * @param uncertain 是否依赖尚未确认的外部条件或不完整声明
     * @author refinex
     */
    private record Fact(
            String kind, String owner, String method, String service, String contextId,
            boolean fixedUrl, String verb, String path, Site site, Site client, Site mapping,
            boolean uncertain
    ) {
    }

    /**
     * 分析单行协议，编译器日志和异常可能携带源码，禁止写入宿主通道。
     *
     * @param arguments 启动器保留参数
     * @throws IOException 宿主关闭输出通道时抛出
     */
    public static void main(String[] arguments) throws IOException {
        var output = System.out;
        var sink = new PrintStream(OutputStream.nullOutputStream());
        System.setErr(sink);
        System.setOut(sink);
        var reader = new CloudReader();
        try {
            var input = new BufferedReader(new InputStreamReader(System.in, UTF_8));
            var request = JSON.fromJson(input.readLine(), Request.class);
            var snapshots = new HashMap<Integer, Source>();
            long size = 0;
            for (var source : request.files) {
                size += source.content.length();
                if (source.id < 0 || !source.name.endsWith(".java")
                        || snapshots.putIfAbsent(source.id, source) != null
                        || snapshots.size() > 4096 || size > 16 * 1024 * 1024) {
                    throw new IllegalArgumentException();
                }
            }
            int work = 0;
            int groups = 0;
            for (var group : request.groups) {
                work += group.visible.size();
                if (++groups > 128 || work > 16384 || reader.facts.size() >= LIMIT) {
                    reader.omitted++;
                    break;
                }
                if (!group.visible.containsAll(group.own)
                        || !snapshots.keySet().containsAll(group.visible)) {
                    reader.omitted++;
                } else if (!group.own.isEmpty()) {
                    try {
                        reader.analyze(snapshots, group);
                    } catch (IOException | RuntimeException | StackOverflowError invalidGroup) {
                        reader.omitted++;
                    }
                }
            }
        } catch (IOException | RuntimeException | LinkageError |
                 StackOverflowError invalidRequest) {
            reader.omitted++;
        }
        reader.send(output);
    }

    /**
     * 在事实边界执行宿主的字节限制，避免多字节标识符导致整份响应无法解析。
     *
     * @param output 唯一允许输出协议数据的通道
     * @throws IOException 输出通道写入失败时抛出
     */
    private void send(PrintStream output) throws IOException {
        var writer = JSON.newJsonWriter(new OutputStreamWriter(output, UTF_8));
        writer.beginObject().name("facts").beginArray();
        // 保留外层对象、遗漏计数和行结束符的空间，逗号计入每条记录。
        int remaining = 8 * 1024 * 1024 - 64;
        for (int index = 0; index < facts.size(); index++) {
            var encoded = JSON.toJson(facts.get(index));
            remaining -= encoded.getBytes(UTF_8).length + 1;
            if (remaining < 0) {
                omitted += facts.size() - index;
                break;
            }
            writer.jsonValue(encoded);
        }
        writer.endArray().name("omitted").value(omitted).endObject();
        writer.flush();
        output.println();
    }

    /**
     * 模块内的源文件和契约使用互不重叠的 URI，防止项目用同名类型冒充框架。
     *
     * @param path 编译器内部的合成路径
     * @param content 内存中的源码
     * @return 只提供字符内容的编译单元
     */
    private static JavaFileObject file(String path, String content) {
        return new SimpleJavaFileObject(URI.create("mem:///" + path), JavaFileObject.Kind.SOURCE) {
            /**
             * {@inheritDoc}
             */
            @Override
            public CharSequence getCharContent(boolean ignoreEncodingErrors) {
                return content;
            }
        };
    }

    /**
     * 为每个模块建立单独的只读编译任务。禁用处理器、插件搜索路径及隐式源码查找。
     *
     * @param snapshots 所有模块共享的只读快照
     * @param group 当前编译任务可见的文件
     * @throws IOException 读取受控编译器资源或关闭文件管理器失败时抛出
     */
    private void analyze(Map<Integer, Source> snapshots, Group group) throws IOException {
        var compiler = ToolProvider.getSystemJavaCompiler();
        var sources = new LinkedHashMap<URI, Source>();
        var units = new ArrayList<JavaFileObject>();
        var errors = new HashMap<URI, TreeSet<Long>>();
        for (int id : group.visible) {
            var source = snapshots.get(id);
            // 可见性已由导入模型给出。把模块描述符混入扁平的快照会让 javac 错误隔离框架类型。
            if (source.name.equals("module-info.java")) {
                continue;
            }
            var name = SourceVersion.isIdentifier(source.name.substring(
                    0,
                    source.name.length() - 5
            ))
                    ? source.name : "Source.java";
            var unit = file("snapshot/" + id + "/" + name, source.content);
            units.add(unit);
            sources.put(unit.toUri(), source);
        }
        CONTRACTS.forEach((name, body) -> {
            int split = name.lastIndexOf('.');
            units.add(file(
                    "contract/" + name.replace('.', '/') + ".java",
                    "package " + name.substring(0, split) + "; public @interface "
                            + name.substring(split + 1) + " { " + body + " }"
            ));
        });
        try (var manager = compiler.getStandardFileManager(
                diagnostic -> {
                }, null, UTF_8
        )) {
            manager.setLocationFromPaths(
                    StandardLocation.CLASS_PATH,
                    List.of(Path.of(System.getProperty("java.class.path")))
            );
            manager.setLocationFromPaths(StandardLocation.SOURCE_PATH, List.of());
            manager.setLocationFromPaths(StandardLocation.ANNOTATION_PROCESSOR_PATH, List.of());
            var task = (JavacTask) compiler.getTask(
                    Writer.nullWriter(), manager, diagnostic -> {
                        // javac 在重载歧义时可能仍返回一个候选符号，必须排除出错的调用表达式。
                        if (diagnostic.getKind() == Diagnostic.Kind.ERROR
                                && diagnostic.getSource() != null) {
                            errors.computeIfAbsent(
                                            diagnostic.getSource().toUri(),
                                            key -> new TreeSet<>()
                                    )
                                    .add(diagnostic.getPosition());
                        }
                    }, List.of("-proc:none", "-implicit:none", "-Xmaxerrs", "10000"), null, units
            );
            var roots = task.parse();
            task.analyze();
            var symbols = new Symbols(task, sources, errors);
            var local = new ArrayList<CompilationUnitTree>();
            for (var root : roots) {
                var source = sources.get(root.getSourceFile().toUri());
                if (source == null) {
                    continue;
                }
                if (group.own.contains(source.id)) {
                    local.add(root);
                }
                var path = new TreePath(root);
                for (var declaration : root.getTypeDecls()) {
                    var element = symbols.trees.getElement(new TreePath(path, declaration));
                    if (element instanceof TypeElement type) {
                        symbols.declare(type, group.own.contains(source.id));
                    }
                }
            }
            if (!symbols.routes.isEmpty()) {
                for (var root : local) {
                    symbols.scan(root, null);
                }
            }
        }
    }

    /**
     * 只向宿主写入可定位、长度有界的事实。
     *
     * @param fact 已脱敏的候选
     */
    private void emit(Fact fact) {
        if (facts.size() >= LIMIT || fact.owner.isBlank() || fact.owner.length() > 512
                || fact.method != null && fact.method.length() > 256) {
            omitted++;
        } else {
            facts.add(fact);
        }
    }

    /**
     * 只取 javac 折叠后的单个常量。路径或动词有多个值时真实契约也会拒绝。
     *
     * @param annotation 实际使用的注解
     * @param key 属性名称
     * @return 属性值，未赋值或显式空数组时为空字符串
     * @throws IllegalArgumentException 无法解析属性或数组含多个值时抛出
     */
    private static String value(AnnotationMirror annotation, String key) {
        for (var entry : annotation.getElementValues().entrySet()) {
            if (!entry.getKey().getSimpleName().contentEquals(key)) {
                continue;
            }
            var value = entry.getValue().getValue();
            if (value instanceof List<?> array) {
                if (array.isEmpty()) {
                    return "";
                }
                if (array.size() != 1) {
                    throw new IllegalArgumentException();
                }
                value = ((AnnotationValue) array.getFirst()).getValue();
            }
            if (value instanceof String text && !text.equals("<error>")) {
                return text;
            }
            if (value instanceof VariableElement constant
                    && constant.getKind() == ElementKind.ENUM_CONSTANT) {
                return constant.getSimpleName().toString();
            }
            throw new IllegalArgumentException();
        }
        return "";
    }

    /**
     * 仅合并语义相同的显式别名，避免把冲突声明当成已解析服务。
     *
     * @param annotation 客户端或方法映射
     * @param key 与 value 等效的属性名
     * @return 两个属性共享的值，未声明时为空
     * @throws IllegalArgumentException 两个非空值冲突或包含未解析常量时抛出
     */
    private static String alias(AnnotationMirror annotation, String key) {
        var explicit = value(annotation, key);
        var implicit = value(annotation, "value");
        if (!explicit.isEmpty() && !implicit.isEmpty() && !explicit.equals(implicit)) {
            throw new IllegalArgumentException();
        }
        return explicit.isEmpty() ? implicit : explicit;
    }

    /**
     * 名称、属性键和路径中都可能嵌入固定认证值。对每段同时检查原始拼写和折叠结果。
     *
     * @param segment 已限制为 ASCII 的单段内容
     * @return 含凭据特征或连续长标识时为真
     */
    private static boolean privateSegment(String segment) {
        var lower = segment.toLowerCase(Locale.ROOT);
        var compact = SEPARATORS.matcher(lower).replaceAll("");
        return compact.length() >= 32 || SENSITIVE.matcher(compact).find()
                || PRIVATE_PART.matcher(lower).find();
    }

    /**
     * 与配置读取器使用同一类服务引用。键或回退值任一受限时丢弃整个占位符。
     *
     * @param key 占位符中待解析的属性名
     * @return 是否能作为公开的服务配置来源
     */
    private static boolean serviceProperty(String key) {
        var name = key.toLowerCase(Locale.ROOT).replace("-", "").replace("_", "");
        if (name.startsWith("spring.")) {
            return switch (name) {
                case "spring.application.name", "spring.cloud.nacos.discovery.service",
                     "spring.cloud.consul.discovery.servicename",
                     "spring.cloud.config.discovery.serviceid" -> true;
                default -> false;
            };
        }
        if (name.startsWith("feign.") || !SERVICE_PROPERTY.matcher(name).matches()
                || PRIVATE_PROPERTY.matcher(name).find()
                || SENSITIVE.matcher(name.replace(".", "")).find()) {
            return false;
        }
        for (var part : key.split("\\.")) {
            if (privateSegment(part)) {
                return false;
            }
        }
        return true;
    }

    /**
     * 服务名必须是主机名，禁止回传端口、协议、凭据、表达式或 URL 路径。
     *
     * @param text 注解中的服务名或上下文标识
     * @return 安全标识或带安全默认值的属性占位符，其余返回空值
     */
    private static String service(String text) {
        if (text.length() > 256) {
            return null;
        }
        var placeholder = SERVICE.matcher(text);
        boolean reference = placeholder.matches();
        if (reference && !serviceProperty(placeholder.group(1))) {
            return null;
        }
        var host = reference ? placeholder.group(2) : text;
        if (host == null) {
            return text;
        }
        if (!host.matches("(?=.*[a-zA-Z])[a-zA-Z0-9.-]{1,96}") || privateSegment(host)) {
            return null;
        }
        return host.equals(URI.create("http://" + host).getHost()) ? text : null;
    }

    /**
     * 按 Spring Cloud 的规则补齐开头斜杠，只去掉客户端前缀的结尾斜杠。
     *
     * @param text 编译期路径常量
     * @param prefix 是否为客户端前缀
     * @return 安全的相对路径，非静态路径和疑似敏感路径返回空值
     */
    private static String path(String text, boolean prefix) {
        String path = prefix ? text.trim() : text;
        if (!PATH.matcher(path).matches() || path.contains("//") || path.contains("..")) {
            return null;
        }
        for (var segment : path.split("/")) {
            if (privateSegment(segment)) {
                return null;
            }
        }
        if (!path.isEmpty() && !path.startsWith("/")) {
            path = "/" + path;
        }
        if (prefix && path.endsWith("/")) {
            path = path.substring(0, path.length() - 1);
        }
        return path;
    }

    /**
     * 用 UTF-16 绝对偏移减去行首位置，避免 javac 展开制表符造成跳转错位。
     *
     * @param lines 编译单元的行索引
     * @param offset 编译器给出的源码绝对偏移
     * @return 零基行号和列号
     */
    private static Map<String, Long> point(LineMap lines, long offset) {
        long line = lines.getLineNumber(offset);
        return Map.of("line", line - 1, "character", offset - lines.getStartPosition(line));
    }

    /**
     * 只在实际调用表达式上记录最近的具名类型和方法。
     *
     * @param owner 调用方类型
     * @param method 所在方法名，字段或初始化块中为空
     * @author refinex
     */
    private record Caller(TypeElement owner, String method) {
    }

    /**
     * 先索引所有可见的客户端，再按编译器选中的接收者和重载关联本模块调用。
     *
     * @author refinex
     */
    private final class Symbols extends TreePathScanner<Void, Caller> {
        /**
         * 声明、注解和表达式的符号与源码位置。
         */
        private final Trees trees;

        /**
         * 展开可继承的接口方法，同时遵守重写和可见性。
         */
        private final Elements elements;

        /**
         * 有权作为结果位置的源码，排除所有合成契约。
         */
        private final Map<URI, Source> sources;

        /**
         * 每份快照中编译错误的绝对偏移，仅用于判断符号是否可信。
         */
        private final Map<URI, TreeSet<Long>> errors;

        /**
         * 父接口可能被多个客户端继承，不能仅凭方法声明反查远端。
         */
        private final Map<TypeElement, Map<ExecutableElement, Fact>> routes = new HashMap<>();

        /**
         * 构造符号索引，生命周期限定为当前生产模块。
         *
         * @param task 已完成类型归属的编译任务
         * @param sources 允许跳转的快照
         * @param errors 编译器的错误位置索引
         */
        Symbols(JavacTask task, Map<URI, Source> sources, Map<URI, TreeSet<Long>> errors) {
            trees = Trees.instance(task);
            elements = task.getElements();
            this.sources = sources;
            this.errors = errors;
        }

        /**
         * 使用声明来源排除项目伪造的框架全限定名和未解析的同名符号。
         *
         * @param annotation javac 提供的注解镜像
         * @return 受控框架注解的全限定名，未确认时为空字符串
         */
        private String identity(AnnotationMirror annotation) {
            var declared = annotation.getAnnotationType();
            if (declared.getKind() == TypeKind.ERROR
                    || !(declared.asElement() instanceof TypeElement type)) {
                return "";
            }
            var name = type.getQualifiedName().toString();
            var path = trees.getPath(type);
            if (path != null && sources.containsKey(path.getCompilationUnit()
                    .getSourceFile()
                    .toUri())) {
                return "";
            }
            return name;
        }

        /**
         * 仅检查当前树节点的错误，未解析的其他依赖不应阻止有效调用跳转。
         *
         * @param unit 所在编译单元
         * @param tree 要确认的调用或注解
         * @return 是否落入编译错误或缺失位置的区域
         */
        private boolean invalid(CompilationUnitTree unit, Tree tree) {
            var positions = trees.getSourcePositions();
            long start = positions.getStartPosition(unit, tree);
            long end = positions.getEndPosition(unit, tree);
            if (start < 0 || end <= start) {
                return true;
            }
            var offsets = errors.get(unit.getSourceFile().toUri());
            var error = offsets == null ? null : offsets.ceiling(start);
            return error != null && error < end;
        }

        /**
         * 严格检查两端的绝对偏移，拒绝合成节点及越界位置。
         *
         * @param unit 所在编译单元
         * @param tree 要定位的注解或调用选择器
         * @return 仅含请求内文件编号和行列的跳转目标
         * @throws IllegalArgumentException 节点没有对应快照或位置不可信时抛出
         */
        private Site site(CompilationUnitTree unit, Tree tree) {
            var source = sources.get(unit.getSourceFile().toUri());
            if (source == null || tree == null || invalid(unit, tree)) {
                throw new IllegalArgumentException();
            }
            var positions = trees.getSourcePositions();
            long start = positions.getStartPosition(unit, tree);
            long end = positions.getEndPosition(unit, tree);
            if (end > source.content.length()) {
                throw new IllegalArgumentException();
            }
            return new Site(
                    source.id, Map.of(
                    "start", point(unit.getLineMap(), start),
                    "end", point(unit.getLineMap(), end)
            )
            );
        }

        /**
         * 从注解的实际使用处取位置，继承的方法落在父接口源码。
         *
         * @param element 声明注解的元素
         * @param annotation 当前元素上的注解
         * @return 可导航的来源位置
         * @throws IllegalArgumentException 当前声明或注解缺少可靠位置时抛出
         */
        private Site site(Element element, AnnotationMirror annotation) {
            var path = trees.getPath(element);
            if (path == null) {
                throw new IllegalArgumentException();
            }
            return site(path.getCompilationUnit(), trees.getTree(element, annotation));
        }

        /**
         * 只在客户端所属模块发出声明，依赖中的契约供解析本地调用使用。
         *
         * @param type 具名顶层或成员类型
         * @param local 是否属于当前模块
         */
        private void declare(TypeElement type, boolean local) {
            var owner = type.getQualifiedName().toString();
            for (var annotation : type.getAnnotationMirrors()) {
                if (identity(annotation).equals(FEIGN)) {
                    try {
                        client(type, annotation, local);
                    } catch (IllegalArgumentException invalidClient) {
                        omitted++;
                    }
                }
            }
            if (local) {
                markers(type, owner, null);
            }
            for (var member : type.getEnclosedElements()) {
                if (member instanceof TypeElement nested) {
                    declare(nested, local);
                } else if (local && member instanceof ExecutableElement method) {
                    var name = method.getKind() == ElementKind.CONSTRUCTOR
                            ? type.getSimpleName().toString() : method.getSimpleName().toString();
                    markers(method, owner, name);
                    for (var parameter : method.getParameters()) {
                        markers(parameter, owner, name);
                    }
                } else if (local && member.getKind() == ElementKind.FIELD) {
                    markers(member, owner, null);
                }
            }
        }

        /**
         * 区分类型、工厂方法及注入点，保留来源而不推断正在运行的 Bean 或注册状态。
         *
         * @param element 可能带 Cloud 注解的声明
         * @param owner 所属类型全限定名
         * @param method 方法或构造器名称，不在方法中时为空
         */
        private void markers(Element element, String owner, String method) {
            var target = element.getKind();
            boolean type = target.isClass() || target == ElementKind.INTERFACE;
            boolean factory = target == ElementKind.METHOD;
            for (var annotation : element.getAnnotationMirrors()) {
                var kind = switch (identity(annotation)) {
                    case BALANCED -> factory || target == ElementKind.FIELD
                            || target == ElementKind.PARAMETER ? "LoadBalanced" : null;
                    case REFRESH -> type || factory ? "RefreshScope" : null;
                    case ENABLE -> type ? "EnableFeign" : null;
                    case DISCOVERY -> type ? "Discovery" : null;
                    default -> null;
                };
                if (kind != null) {
                    try {
                        emit(new Fact(
                                kind, owner, method, null, null, false, null, null,
                                site(element, annotation), null, null, uncertain(element, kind)
                        ));
                    } catch (IllegalArgumentException invalidMarker) {
                        omitted++;
                    }
                }
            }
        }

        /**
         * 只有明确支持的客户端类型才把负载均衡声明视作已知用途，保留其他静态候选。
         *
         * @param element 已确认存在 Cloud 标记的声明
         * @param kind 标记对应的协议种类
         * @return 类型尚未解析、工厂没有返回值或客户端类型未知时为真
         */
        private boolean uncertain(Element element, String kind) {
            var type = element instanceof ExecutableElement method
                    ? method.getReturnType() : element.asType();
            if (type.getKind() == TypeKind.ERROR || type.getKind() == TypeKind.VOID) {
                return true;
            }
            if (!kind.equals("LoadBalanced")) {
                return false;
            }
            if (!(type instanceof DeclaredType declared)
                    || !(declared.asElement() instanceof TypeElement client)
                    || trees.getPath(client) != null) {
                return true;
            }
            return switch (client.getQualifiedName().toString()) {
                case "org.springframework.web.client.RestTemplate",
                     "org.springframework.web.client.RestClient.Builder",
                     "org.springframework.web.reactive.function.client.WebClient.Builder" -> false;
                default -> true;
            };
        }

        /**
         * Feign 支持单继承的非泛型目标，SpringMvcContract 拒绝接口级 MVC 路径。
         *
         * @param type 客户端接口
         * @return 继承链是否存在解析不完整的父类型
         * @throws IllegalArgumentException 目标不符合受支持的契约或继承链存在环时抛出
         */
        private boolean hierarchy(TypeElement type) {
            if (type.getKind() != ElementKind.INTERFACE || !type.getTypeParameters().isEmpty()) {
                throw new IllegalArgumentException();
            }
            var seen = new HashSet<TypeElement>();
            while (seen.add(type)) {
                if (type.getInterfaces().size() > 1 || mapping(type) != null) {
                    throw new IllegalArgumentException();
                }
                if (type.getInterfaces().isEmpty()) {
                    return false;
                }
                var parent = type.getInterfaces().getFirst();
                if (parent.getKind() == TypeKind.ERROR
                        || !(parent instanceof DeclaredType declared)) {
                    return true;
                }
                type = (TypeElement) declared.asElement();
            }
            throw new IllegalArgumentException();
        }

        /**
         * 识别受信 Spring Web 的直接映射和标准组合映射。
         *
         * @param element 接口或方法声明
         * @return 唯一的映射注解，没有时为空
         * @throws IllegalArgumentException 同一声明携带多种映射时抛出
         */
        private AnnotationMirror mapping(Element element) {
            AnnotationMirror result = null;
            for (var annotation : element.getAnnotationMirrors()) {
                switch (identity(annotation)) {
                    case WEB + "RequestMapping", WEB + "GetMapping", WEB + "PostMapping",
                         WEB + "PutMapping", WEB + "PatchMapping", WEB + "DeleteMapping" -> {
                        if (result != null) {
                            throw new IllegalArgumentException();
                        }
                        result = annotation;
                    }
                    default -> {
                    }
                }
            }
            return result;
        }

        /**
         * 保留客户端路径和服务属性的不同来源，直连地址即使是占位符也不能连到注册中心。
         *
         * @param type 客户端接口
         * @param annotation 已确认的客户端注解
         * @param local 是否允许在当前模块发出声明
         * @throws IllegalArgumentException 客户端契约、别名或源码位置无效时抛出
         */
        private void client(TypeElement type, AnnotationMirror annotation, boolean local) {
            boolean incomplete = hierarchy(type);
            var service = service(alias(annotation, "name"));
            var context = value(annotation, "contextId");
            var contextId = service(context);
            var url = value(annotation, "url");
            var prefix = path(value(annotation, "path"), true);
            var site = site(type, annotation);
            boolean uncertain = incomplete || service == null || service.startsWith("$")
                    || !context.isEmpty() && (contextId == null || contextId.startsWith("$"))
                    || url.contains("${") || url.contains("#{") || prefix == null;
            // 未配置 contextId 时宿主可使用服务名。显式值被隐藏时禁止套用该回退规则。
            if (!context.isEmpty() && contextId == null) {
                contextId = "";
            }
            var client = new Fact(
                    "Client", type.getQualifiedName().toString(), null, service, contextId,
                    !url.isBlank(), null, prefix, site, null, null, uncertain
            );
            if (local) {
                emit(client);
            }
            var methods = new HashMap<ExecutableElement, Fact>();
            for (var method : ElementFilter.methodsIn(elements.getAllMembers(type))) {
                if (!method.getModifiers().contains(Modifier.ABSTRACT)
                        || method.getAnnotationMirrors().stream()
                        .anyMatch(marker -> identity(marker).equals("feign.FeignIgnore"))) {
                    continue;
                }
                try {
                    var route = route(client, method);
                    methods.put(method, route);
                    if (local) {
                        emit(route);
                    }
                } catch (IllegalArgumentException invalidRoute) {
                    omitted++;
                }
            }
            if (!methods.isEmpty()) {
                routes.put(type, methods);
            }
        }

        /**
         * 只读直接出现在实际继承方法上的注解，重写且移除注解时不能回退到父接口。
         *
         * @param client 已解析的客户端声明
         * @param method javac 判定可调用的抽象方法
         * @return 包含客户端前缀及实际来源的单个映射
         * @throws IllegalArgumentException 方法无映射、动词不唯一或位置不可信时抛出
         */
        private Fact route(Fact client, ExecutableElement method) {
            var annotation = mapping(method);
            if (annotation == null) {
                throw new IllegalArgumentException();
            }
            var verb = switch (identity(annotation)) {
                case WEB + "GetMapping" -> "GET";
                case WEB + "PostMapping" -> "POST";
                case WEB + "PutMapping" -> "PUT";
                case WEB + "DeleteMapping" -> "DELETE";
                case WEB + "PatchMapping" -> "PATCH";
                default -> value(annotation, "method");
            };
            var relative = path(alias(annotation, "path"), false);
            var route = client.path == null || relative == null ? null : client.path + relative;
            var site = site(method, annotation);
            boolean uncertain = client.uncertain || route == null
                    || method.getReturnType().getKind() == TypeKind.ERROR;
            boolean direct = client.fixedUrl;
            boolean annotated = false;
            for (var parameter : method.getParameters()) {
                var type = parameter.asType();
                uncertain |= type.getKind() == TypeKind.ERROR;
                annotated |= parameter.getAnnotationMirrors().stream()
                        .map(this::identity)
                        .anyMatch(name -> switch (name) {
                            case WEB + "PathVariable", WEB + "RequestParam", WEB + "RequestHeader",
                                 "org.springframework.cloud.openfeign.SpringQueryMap",
                                 "feign.QueryMap" -> true;
                            default -> false;
                        });
                // Feign 允许 URI 参数逐次覆盖目标地址，此时不能映射到已知服务实例。
                if (type instanceof DeclaredType declared
                        && declared.asElement() instanceof TypeElement argument
                        && argument.getQualifiedName().contentEquals("java.net.URI")) {
                    uncertain = true;
                    direct = true;
                }
            }
            // SpringMvcContract 警告未绑定的 GET 参数可能被编码为正文并导致实际请求变为 POST。
            uncertain |= (verb.isEmpty() || verb.equals("GET"))
                    && !method.getParameters().isEmpty() && !annotated;
            return new Fact(
                    "Mapping", client.owner, method.getSimpleName().toString(), client.service,
                    client.contextId, direct, verb.isEmpty() ? "GET" : verb,
                    "".equals(route) ? "/" : route, site, client.site, site, uncertain
            );
        }

        /**
         * 内部类型切换到自己的调用上下文，匿名类型不冒用外围类的方法名。
         *
         * @param node 当前类型声明
         * @param caller 外围调用上下文
         * @return 无聚合值
         */
        @Override
        public Void visitClass(ClassTree node, Caller caller) {
            var element = trees.getElement(getCurrentPath());
            var nested = element instanceof TypeElement type ? new Caller(type, null) : null;
            return super.visitClass(node, nested);
        }

        /**
         * 进入方法时保留声明类型，构造器使用可读的类名。
         *
         * @param node 方法或构造器声明
         * @param caller 所在类型
         * @return 无聚合值
         */
        @Override
        public Void visitMethod(MethodTree node, Caller caller) {
            if (caller == null) {
                return null;
            }
            var method =
                    node.getReturnType() == null ? caller.owner.getSimpleName() : node.getName();
            return super.visitMethod(node, new Caller(caller.owner, method.toString()));
        }

        /**
         * 只关联静态接收者为客户端接口且实际重载唯一的调用，忽略字符串和方法引用。
         *
         * @param node 方法调用表达式
         * @param caller 所在具名类型及最近的声明方法
         * @return 无聚合值
         */
        @Override
        public Void visitMethodInvocation(MethodInvocationTree node, Caller caller) {
            if (caller != null) {
                var path = getCurrentPath();
                var select = node.getMethodSelect();
                Element receiver = caller.owner;
                if (select instanceof MemberSelectTree member) {
                    var expression = new TreePath(
                            new TreePath(path, select),
                            member.getExpression()
                    );
                    var type = trees.getTypeMirror(expression);
                    receiver = type instanceof DeclaredType declared
                            && type.getKind() == TypeKind.DECLARED
                            ? declared.asElement() : null;
                }
                var methods = routes.get(receiver);
                if (methods != null) {
                    var unit = path.getCompilationUnit();
                    if (invalid(unit, node)) {
                        omitted++;
                    } else {
                        var route = methods.get(trees.getElement(path));
                        if (route != null) {
                            try {
                                emit(new Fact(
                                        "Call",
                                        caller.owner.getQualifiedName().toString(),
                                        caller.method,
                                        route.service,
                                        route.contextId,
                                        route.fixedUrl,
                                        route.verb,
                                        route.path,
                                        site(unit, select),
                                        route.client,
                                        route.mapping,
                                        route.uncertain
                                ));
                            } catch (IllegalArgumentException invalidInvocation) {
                                omitted++;
                            }
                        }
                    }
                }
            }
            return super.visitMethodInvocation(node, caller);
        }
    }
}
