import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import com.google.gson.JsonParser;
import com.sun.source.tree.ClassTree;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TreePath;
import com.sun.source.util.Trees;
import org.springframework.boot.context.properties.bind.DataObjectPropertyName;
import org.springframework.boot.context.properties.source.ConfigurationPropertyName;
import org.springframework.boot.convert.ApplicationConversionService;
import org.springframework.boot.env.OriginTrackedMapPropertySource;
import org.springframework.boot.env.PropertiesPropertySourceLoader;
import org.springframework.boot.env.YamlPropertySourceLoader;
import org.springframework.core.convert.ConversionFailedException;
import org.springframework.core.env.Profiles;
import org.springframework.core.io.ByteArrayResource;
import org.springframework.ide.vscode.java.properties.antlr.parser.AntlrParser;
import org.yaml.snakeyaml.LoaderOptions;
import org.yaml.snakeyaml.Yaml;
import org.yaml.snakeyaml.constructor.SafeConstructor;
import org.yaml.snakeyaml.error.MarkedYAMLException;
import org.yaml.snakeyaml.nodes.MappingNode;
import org.yaml.snakeyaml.nodes.Node;
import org.yaml.snakeyaml.nodes.ScalarNode;
import org.yaml.snakeyaml.nodes.SequenceNode;
import org.yaml.snakeyaml.nodes.Tag;

import javax.lang.model.SourceVersion;
import javax.lang.model.element.AnnotationMirror;
import javax.lang.model.element.AnnotationValue;
import javax.lang.model.element.Element;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.type.DeclaredType;
import javax.lang.model.type.TypeKind;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.util.ElementFilter;
import javax.tools.JavaFileObject;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.io.PrintStream;
import java.io.StringReader;
import java.io.Writer;
import java.net.URI;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.regex.Pattern;

import static java.nio.charset.StandardCharsets.UTF_8;

/**
 * 在单次请求内对齐 Spring Boot 的属性源与编译器符号。只有白名单允许的控制项和
 * 显式请求的微服务标识可以跨进程，地址、凭据和未经筛选的属性值留在本进程内。
 *
 * @author refinex
 */
public final class ConfigurationReader {
    /**
     * 空字段也显式写出，避免把未知的来源条件解释为默认值。
     */
    private static final Gson JSON = new GsonBuilder().serializeNulls().create();

    /**
     * 编译器和元数据中的类型名不能参与类加载。只检查固定的 JDK 标量类型。
     */
    private static final List<Class<?>> SCALARS = List.of(
            Integer.class, Long.class, Byte.class, Short.class,
            Float.class, Double.class, Boolean.class
    );

    /**
     * 限制路径片段，避免把表达式、带凭据的 URL 或 Java 注解常量当作键传回。
     */
    private static final Pattern KEY = Pattern.compile(
            "(?=.{1,512}$)(?:[\\p{L}\\p{N}_.-]++|\\[[\\p{L}\\p{N}_./-]++])++"
    );

    /**
     * 唯一允许作为启动条件回传的控制属性。
     */
    private static final Pattern CONTROL = Pattern.compile(
            "spring\\.profiles\\.(active|default|include|group\\.[\\w.-]+)(\\[\\d+])?"
    );

    /**
     * 受限的服务标识，不接受地址、端口、表达式或 URI 片段。
     */
    private static final Pattern IDENTIFIER = Pattern.compile(
            "(?=.*[a-zA-Z])[a-zA-Z0-9][a-zA-Z0-9_-]{0,95}"
    );

    /**
     * 可供 Feign 和注册名占位符引用的本地服务属性，禁止任意 name 和任意配置引用。
     */
    private static final Pattern SERVICE_PROPERTY = Pattern.compile(
            "(?:[a-z][a-z0-9]{0,47}\\.){1,6}service(?:id|name|\\.name)?"
    );

    /**
     * 有些凭据和地址本身也是合法标识符。规范化后再过滤常见敏感键及字面量。
     */
    private static final Pattern PRIVATE = Pattern.compile(
            "secret|password|passwd|pwd|passphrase|credential|token|cookie|auth|apikey|"
                    + "accesskey|privatekey|signingkey|keystore|bearer|signature|passcode|"
                    + "connectionstring|datasource|jdbc|localhost|username|accessid|encryption|"
                    + "^(?:akia|asia|ghp|gho|ghu|ghs|ghr|githubpat|sklive|skproj|xox[baprs])"
    );

    /**
     * 只在已知网关版本的路由列表和 MVC 路由映射中解析谓词。
     */
    private static final Pattern ROUTE = Pattern.compile(
            "spring\\.cloud\\.gateway\\.(?:(?:mvc|server\\.web(?:mvc|flux))\\.)?"
                    + "(?:routes\\[\\d{1,6}]|routesmap(?:\\.[a-z0-9]+|\\[[a-z0-9]+]))"
                    + "\\.(id|uri|predicates\\[\\d{1,6}](?:\\.args\\..+)?)"
    );

    /**
     * 路径只保留静态片段和常见通配符，拒绝主机、查询串、转义及内联表达式。
     */
    private static final Pattern PATH = Pattern.compile("(?:/[A-Za-z0-9_{}*-]{1,64}){0,24}/?");

    /**
     * 只提取影响配置来源、服务发现和自动注册的开关。
     */
    private static final Set<String> SWITCHES = Set.of(
            "spring.cloud.discovery.enabled",
            "spring.cloud.serviceregistry.autoregistration.enabled",
            "spring.cloud.nacos.discovery.enabled",
            "spring.cloud.nacos.discovery.registerenabled",
            "spring.cloud.nacos.config.enabled",
            "spring.cloud.consul.enabled",
            "spring.cloud.consul.discovery.enabled",
            "spring.cloud.consul.discovery.register",
            "spring.cloud.consul.serviceregistry.enabled",
            "spring.cloud.consul.serviceregistry.autoregistration.enabled",
            "spring.cloud.consul.config.enabled",
            "spring.cloud.config.enabled",
            "spring.cloud.gateway.enabled",
            "spring.cloud.gateway.mvc.enabled",
            "spring.cloud.gateway.server.webmvc.enabled",
            "spring.cloud.gateway.server.webflux.enabled",
            "spring.cloud.gateway.discovery.locator.enabled",
            "spring.cloud.gateway.server.webflux.discovery.locator.enabled"
    );

    /**
     * 本文件是否允许导出经过筛选的拓扑信息。显式附加属性源始终关闭。
     */
    private boolean cloud;

    /**
     * 单次分析共享的等值编号表。隔离可见标识与未公开标量，避免通过编号推断敏感值。
     */
    private final Map<Object, Integer> values = new HashMap<>();

    /**
     * 配置文档的属性记录，仅保留值的形态与请求内编号。
     */
    private final List<Map<String, Object>> entries = new ArrayList<>();

    /**
     * 经编译器确认的配置声明与引用。
     */
    private final List<Map<String, Object>> bindings = new ArrayList<>();

    /**
     * 仅供宿主二次核准的类路径资源名称。
     */
    private final List<Map<String, Object>> sources = new ArrayList<>();

    /**
     * 无原始异常消息的定位信息。
     */
    private final List<Map<String, Object>> issues = new ArrayList<>();

    /**
     * 无法静态确认的输入或声明数。
     */
    private int omitted;

    /**
     * 每次启动独立分配编号，避免跨请求关联敏感值。
     */
    private ConfigurationReader() {
    }

    /**
     * 单次编译只包含一个模块与宿主确认可见的依赖。
     *
     * @param own 允许返回声明位置的本模块文件编号
     * @param visible 编译时可见的完整文件编号集合，包含本模块
     * @author refinex
     */
    private record Group(Set<Integer> own, Set<Integer> visible) {
    }

    /**
     * 宿主筛选的内存快照，文件名只用于选择解析器和判断 Java 顶层类型。
     *
     * @param id 宿主分配的文件编号
     * @param name 不含路径的文件名
     * @param content 解码后的完整文本
     * @author refinex
     */
    private record Source(int id, String name, String content) {
        /**
         * 仅把合法标识符放入合成 URI，杜绝磁盘文件路径。
         *
         * @return 绑定当前快照的只读编译单元
         */
        JavaFileObject file() {
            var safe = SourceVersion.isIdentifier(name.substring(0, name.length() - 5))
                    ? name : "Source.java";
            var uri = URI.create("mem:///" + id + "/" + safe);
            return new SimpleJavaFileObject(uri, JavaFileObject.Kind.SOURCE) {
                /**
                 * {@inheritDoc}
                 */
                @Override
                public CharSequence getCharContent(boolean ignoreEncodingErrors) {
                    return content;
                }
            };
        }
    }

    /**
     * 将 SnakeYAML 和 ANTLR 的码点索引以及 javac 的 UTF-16 偏移统一到编辑器坐标。
     *
     * @author refinex
     */
    private static final class Text {
        /**
         * 位置只能引用本次快照。
         */
        private final Source source;

        /**
         * 每行首个 UTF-16 码元的绝对偏移。
         */
        private final List<Integer> lines = new ArrayList<>();

        /**
         * 包含文件末尾的码点到 UTF-16 偏移映射。
         */
        private final int[] offsets;

        /**
         * 预先索引换行和代理对，避免定位大量键时重复扫描文档。
         *
         * @param source 待索引的内存文件
         */
        Text(Source source) {
            this.source = source;
            var text = source.content;
            offsets = new int[text.length() + 1];
            lines.add(0);
            int index = 0;
            for (int cursor = 0; cursor < text.length(); ) {
                offsets[index++] = cursor;
                int code = text.codePointAt(cursor);
                cursor += Character.charCount(code);
                if (code == '\n' || code == '\r' && !text.startsWith("\n", cursor)) {
                    lines.add(cursor);
                }
            }
            offsets[index] = text.length();
        }

        /**
         * 保留制表符宽度为一个码元，行列均从零开始。
         *
         * @param offset UTF-16 绝对偏移
         * @return 文本中的行列
         */
        private Map<String, Integer> point(int offset) {
            int index = Collections.binarySearch(lines, offset);
            int line = index < 0 ? -index - 2 : index;
            return Map.of("line", line, "character", offset - lines.get(line));
        }

        /**
         * 只允许向宿主发送快照内的半开范围。
         *
         * @param start 起始 UTF-16 偏移
         * @param end 终止 UTF-16 偏移
         * @return 带来源编号的编辑器范围
         * @throws IllegalArgumentException 偏移超界或顺序无效时抛出
         */
        Map<String, Object> site(int start, int end) {
            if (start < 0 || end < start || end > source.content.length()) {
                throw new IllegalArgumentException();
            }
            return Map.of(
                    "id", source.id, "range", Map.of("start", point(start), "end", point(end))
            );
        }

        /**
         * 从解析器的码点区间还原原文范围。
         *
         * @param node 组合阶段保留了标记的节点
         * @return 原始键或列表项的定位
         */
        Map<String, Object> site(Node node) {
            return site(
                    offsets[node.getStartMark().getIndex()],
                    offsets[node.getEndMark().getIndex()]
            );
        }
    }

    /**
     * 一行请求只产生一行脱敏答复。框架和编译器的诊断可能携带原值，禁止直连协议流。
     *
     * @param args 启动器保留参数
     */
    public static void main(String[] args) {
        var output = System.out;
        var sink = new PrintStream(OutputStream.nullOutputStream());
        System.setErr(sink);
        System.setOut(sink);
        var reader = new ConfigurationReader();
        var bootstrap = new ConfigurationReader();
        try {
            var input = new BufferedReader(new InputStreamReader(System.in, UTF_8));
            var request = JsonParser.parseString(input.readLine()).getAsJsonObject();
            var export = request.get("cloud");
            bootstrap.cloud = export != null && export.isJsonPrimitive()
                    && export.getAsJsonPrimitive().isBoolean() && export.getAsBoolean();
            var additional = request.has("additional")
                    ? Set.of(JSON.fromJson(request.get("additional"), Integer[].class))
                    : Set.<Integer>of();
            var java = new LinkedHashMap<Integer, Source>();
            for (var source : JSON.fromJson(request.get("files"), Source[].class)) {
                if (source.name.endsWith(".java")) {
                    java.put(source.id, source);
                } else {
                    reader.cloud = bootstrap.cloud && !additional.contains(source.id);
                    if (reader.cloud && source.name.matches(
                            "bootstrap(?:-.+)?\\.(?:properties|ya?ml)")) {
                        bootstrap.configuration(new Text(source));
                    } else {
                        reader.configuration(new Text(source));
                    }
                }
            }
            var groups = request.has("groups")
                    ? JSON.fromJson(request.get("groups"), Group[].class)
                    : new Group[]{new Group(java.keySet(), java.keySet())};
            for (var group : groups) {
                try {
                    if (!group.visible.containsAll(group.own)) {
                        reader.omitted++;
                        continue;
                    }
                    if (!Collections.disjoint(group.own, java.keySet())) {
                        reader.analyze(java, group);
                    }
                } catch (IOException | RuntimeException | StackOverflowError invalidGroup) {
                    reader.omitted++;
                }
            }
        } catch (IOException | RuntimeException | LinkageError | StackOverflowError invalid) {
            reader.omitted++;
        }
        var reply = new LinkedHashMap<String, Object>(Map.of(
                "entries", reader.entries, "bindings", reader.bindings, "sources", reader.sources,
                "issues", reader.issues, "omitted", reader.omitted
        ));
        if (bootstrap.cloud) {
            // 旧版引导上下文可能根本没有启用，解析失败不能抑制普通配置诊断。
            reader.entries.addAll(bootstrap.entries);
            reader.issues.addAll(bootstrap.issues);
            reply.put("bootstrapOmitted", bootstrap.omitted);
        }
        output.println(JSON.toJson(reply));
    }

    /**
     * 使用固定诊断类别，禁止把失败时的源码或异常文本传回给宿主。
     *
     * @param kind 协议定义的错误类别
     * @param site 失败的键或最近可用位置
     * @param key 可验证的键，未知时为空
     */
    private void issue(String kind, Map<String, Object> site, String key) {
        var issue = new LinkedHashMap<String, Object>();
        issue.put("kind", kind);
        issue.put("site", site);
        issue.put("key", key != null && KEY.matcher(key).matches() ? key : null);
        issues.add(issue);
    }

    /**
     * 以文件为失败边界，语法错误不能使部分结果参与跨文件覆盖。
     *
     * @param text 待加载配置
     */
    private void configuration(Text text) {
        int initial = entries.size();
        try {
            var name = text.source.name;
            if (name.endsWith(".properties")) {
                properties(text);
            } else if (name.endsWith(".yaml") || name.endsWith(".yml")) {
                yaml(text);
            } else {
                issue("Unsupported", text.site(0, 0), null);
                omitted++;
            }
            return;
        } catch (MarkedYAMLException invalid) {
            var mark = invalid.getProblemMark();
            int offset = mark == null ? 0 : text.offsets[mark.getIndex()];
            issue("Parse", text.site(offset, offset), null);
        } catch (IOException | RuntimeException | StackOverflowError invalid) {
            issue("Parse", text.site(0, 0), null);
        }
        entries.subList(initial, entries.size()).clear();
        omitted++;
    }

    /**
     * 使用 Spring Tools 的属性语法树标记每次定义，交由 Boot 处理转义、列表及文档分隔。
     * 相同键被属性源覆盖前必须能区分，否则无法报告重复定义。
     *
     * @param text 属性快照
     * @throws IOException Boot 无法读取内存资源时抛出
     */
    private void properties(Text text) throws IOException {
        var content = text.source.content;
        var loader = new PropertiesPropertySourceLoader();
        var raw = loader.load("snapshot", new ByteArrayResource(content.getBytes(UTF_8)), UTF_8);
        // Spring Tools 对合法的 Unicode 转义键也会报告语法错误，只借用其跨度并与 Boot 逐项核对。
        var parsed = new AntlrParser().parse(content);
        var tagged = new StringBuilder();
        var sites = new ArrayList<Map<String, Object>>();
        int cursor = 0;
        for (var pair : parsed.ast.getPropertyValuePairs()) {
            var key = pair.getKey();
            int start = text.offsets[key.getOffset()];
            int end = text.offsets[key.getOffset() + key.getLength()];
            tagged.append(content, cursor, start).append(sites.size()).append('.');
            sites.add(text.site(start, end));
            cursor = start;
        }
        tagged.append(content, cursor, content.length());
        var resource = new ByteArrayResource(tagged.toString().getBytes(UTF_8));
        var loaded = loader.load("positions", resource, UTF_8);
        if (loaded.size() != raw.size()) {
            issue("Unsupported", text.site(0, 0), null);
            omitted++;
            return;
        }
        for (int document = 0; document < loaded.size(); document++) {
            var source = (OriginTrackedMapPropertySource) loaded.get(document);
            var original = (OriginTrackedMapPropertySource) raw.get(document);
            var keys = new LinkedHashMap<String, Map<String, Object>>();
            var properties = new LinkedHashMap<String, String>();
            for (var taggedKey : source.getPropertyNames()) {
                int dot = taggedKey.indexOf('.');
                var key = taggedKey.substring(dot + 1);
                var site = sites.get(Integer.parseInt(taggedKey.substring(0, dot)));
                if (keys.put(key, site) != null) {
                    issue("Duplicate", site, key);
                }
                properties.put(key, source.getProperty(taggedKey).toString());
            }
            if (!properties.keySet().equals(original.getSource().keySet())
                    || properties.entrySet().stream().anyMatch(entry ->
                    !entry.getValue().equals(original.getProperty(entry.getKey())))) {
                issue("Unsupported", text.site(0, 0), null);
                omitted++;
                continue;
            }
            document(document, original, keys);
        }
    }

    /**
     * 先限制节点图并收集精确键范围，再只接受 Boot 实际扁平化的属性。
     *
     * @param text YAML 快照
     * @throws IOException Boot 无法读取内存资源时抛出
     */
    private void yaml(Text text) throws IOException {
        var options = new LoaderOptions();
        options.setMaxAliasesForCollections(0);
        var yaml = new Yaml(new SafeConstructor(options));
        var locations = new ArrayList<Map<String, Map<String, Object>>>();
        for (var root : yaml.composeAll(new StringReader(text.source.content))) {
            if (root.getTag().equals(Tag.NULL)) {
                continue;
            }
            var keys = new LinkedHashMap<String, Map<String, Object>>();
            if (!(root instanceof MappingNode)) {
                issue("Unsupported", text.site(root), null);
                omitted++;
                return;
            }
            if (!collect(text, root, "", root, keys)) {
                omitted++;
                return;
            }
            locations.add(keys);
        }
        var resource = new ByteArrayResource(text.source.content.getBytes(UTF_8));
        var loaded = new YamlPropertySourceLoader().load("snapshot", resource);
        if (loaded.size() != locations.size()) {
            issue("Unsupported", text.site(0, 0), null);
            omitted++;
            return;
        }
        for (int document = 0; document < loaded.size(); document++) {
            var source = (OriginTrackedMapPropertySource) loaded.get(document);
            document(document, source, locations.get(document));
        }
    }

    /**
     * YAML 键和列表位置来自节点标记。拒绝别名、合并、自定义标签和非标量键，
     * 防止 Boot 放宽别名上限后展开递归结构。
     *
     * @param text 原始快照
     * @param node 当前节点
     * @param prefix 上层属性路径
     * @param token 当前键或列表项
     * @param keys 本文档的键范围索引
     * @return 是否可以安全交给 Boot
     */
    private boolean collect(
            Text text, Node node, String prefix, Node token, Map<String, Map<String, Object>> keys
    ) {
        if (node.getAnchor() != null || prefix.length() > 512 || !Set.of(
                Tag.MAP, Tag.SEQ, Tag.STR, Tag.INT, Tag.FLOAT, Tag.NULL, Tag.BOOL, Tag.TIMESTAMP
        ).contains(node.getTag())) {
            issue("Unsupported", text.site(token), null);
            return false;
        }
        if (node instanceof MappingNode map) {
            var names = new HashSet<String>();
            for (var entry : map.getValue()) {
                if (!(entry.getKeyNode() instanceof ScalarNode key)
                        || key.getAnchor() != null || key.getTag().equals(Tag.MERGE)) {
                    issue("Unsupported", text.site(entry.getKeyNode()), null);
                    return false;
                }
                var name = key.getValue();
                var path = prefix.isEmpty() || name.startsWith("[")
                        ? prefix + name : prefix + "." + name;
                if (!names.add(name)) {
                    issue("Duplicate", text.site(key), path);
                    return false;
                }
                if (!collect(text, entry.getValueNode(), path, key, keys)) {
                    return false;
                }
            }
        } else if (node instanceof SequenceNode sequence && !sequence.getValue().isEmpty()) {
            int index = 0;
            for (var child : sequence.getValue()) {
                if (!collect(text, child, prefix + "[" + index++ + "]", child, keys)) {
                    return false;
                }
            }
        } else if (keys.put(prefix, text.site(token)) != null) {
            issue("Duplicate", text.site(token), prefix);
        }
        return true;
    }

    /**
     * 只返回 Boot 确认的名称、经过白名单验证的激活条件以及可选的微服务事实。
     *
     * @param index 文件内从零开始的文档序号
     * @param source 保留 YAML 标量原始类型的 Boot 属性源
     * @param keys 当前文档的键位置
     */
    private void document(
            int index, OriginTrackedMapPropertySource source, Map<String, Map<String, Object>> keys
    ) {
        var properties = source.getPropertyNames();
        var names = new HashMap<ConfigurationPropertyName, String>();
        var profiles = new ArrayList<String>();
        var activation = ConfigurationPropertyName.of("spring.config.activate.on-profile");
        var conditions = activation.getParent();
        var legacy = ConfigurationPropertyName.of("spring.profiles");
        for (var key : properties) {
            var name = ConfigurationPropertyName.adapt(key, '.');
            var site = keys.get(key);
            boolean profile = name.equals(activation)
                    || name.isLastElementIndexed() && name.getParent().equals(activation);
            if (name.equals(legacy) || legacy.isParentOf(name) && name.isLastElementIndexed()
                    || !profile && (name.equals(conditions) || conditions.isAncestorOf(name))) {
                // 云平台及旧版 Profile 的适用性取决于运行环境或项目版本。
                if (site != null) {
                    issue("Unsupported", site, key);
                }
                omitted++;
                return;
            }
            if (site == null || !KEY.matcher(key).matches() || name.isEmpty()) {
                omitted++;
                if (profile) {
                    return;
                }
                continue;
            }
            if (names.put(name, key) != null) {
                issue("Conflict", site, key);
            }
            if (profile) {
                var expression = source.getProperty(key).toString().strip();
                if (!expression.matches("[\\w.()&|!, +@/-]{1,512}")) {
                    issue("Unsupported", site, key);
                    omitted++;
                    return;
                }
                try {
                    for (var part : expression.split(",", -1)) {
                        Profiles.of(part.trim());
                    }
                } catch (IllegalArgumentException invalidProfile) {
                    issue("Parse", site, key);
                    omitted++;
                    return;
                }
                profiles.add(expression);
            }
        }
        var profile = profiles.isEmpty() ? null : String.join(",", profiles);
        for (var key : properties) {
            var name = ConfigurationPropertyName.adapt(key, '.');
            if (!keys.containsKey(key) || !KEY.matcher(key).matches() || name.isEmpty()) {
                continue;
            }
            var scalar = source.getProperty(key);
            var value = scalar.toString();
            String control = null;
            if (CONTROL.matcher(name.toString()).matches()) {
                if (value.matches("[\\w., +@-]{1,512}")) {
                    control = value;
                } else {
                    issue("Unsupported", keys.get(key), key);
                    omitted++;
                }
            }
            var entry = new LinkedHashMap<String, Object>();
            entry.put("key", key);
            entry.put("canonical", name.toString());
            entry.put("site", keys.get(key));
            entry.put("document", index);
            entry.put("profile", profile);
            entry.put("control", control);
            Object identity = value;
            if (cloud) {
                var fact = cloudFact(key, value.strip(), source);
                if (fact != null) {
                    entry.put("cloud", fact);
                    identity = List.of("cloud", value);
                }
            }
            entry.put("valueId", values.computeIfAbsent(identity, ignored -> values.size()));
            var shape = shape(value.strip());
            entry.put("shape", shape);
            entry.put("invalidTypes", invalidTypes(scalar, shape));
            entries.add(entry);
        }
    }

    /**
     * 识别服务逻辑名、负载均衡目标和配置来源。绝不访问环境、地址或导入的资源。
     * Feign 的方括号映射键可保留上下文标识中的点。只记录直连标志，逐段排除敏感键。
     *
     * @param key 原始属性名，保留映射键的大小写
     * @param value 去除首尾空白后的标量，仅在本进程使用
     * @param source 当前文档，展开形式的谓词参数需要同一文档的类型佐证
     * @return 只包含白名单字段的事实，动态、未知或不允许的项返回 null
     */
    private static Map<String, Object> cloudFact(
            String key, String value, OriginTrackedMapPropertySource source
    ) {
        if (value.isEmpty() || value.length() > 4096) {
            return null;
        }
        var name = uniform(key);
        if (SWITCHES.contains(name)) {
            return switch (value.toLowerCase(Locale.ROOT)) {
                case "on", "yes", "true", "1" -> Map.of("kind", "Switch", "enabled", true);
                case "off", "no", "false", "0" -> Map.of("kind", "Switch", "enabled", false);
                default -> null;
            };
        }
        if (name.startsWith("spring.config.import")
                && name.matches("spring\\.config\\.import(?:\\[\\d+])?")) {
            var kinds = new ArrayList<String>();
            for (var candidate : value.split(",")) {
                var location = candidate.strip();
                if (location.startsWith("optional:")) {
                    location = location.substring("optional:".length());
                }
                var kind = switch (location.split(":", 2)[0]) {
                    case "configserver" -> "ConfigServer";
                    case "consul" -> "ConsulConfig";
                    case "nacos" -> "NacosConfig";
                    default -> null;
                };
                if (kind != null && location.contains(":") && !kinds.contains(kind)) {
                    kinds.add(kind);
                }
            }
            return kinds.isEmpty() ? null : Map.of("kind", "Imports", "values", kinds);
        }
        if (serviceProperty(key)) {
            return logicalName(value);
        }
        if (name.endsWith(".url") && name.matches(
                "(?:spring\\.cloud\\.open)?feign\\.client\\.config"
                        + "(?:\\.[a-z0-9]+|\\[[a-z0-9]+(?:\\.[a-z0-9]+)*])\\.url")) {
            if (key.contains("[")) {
                var client = key.substring(key.indexOf('[') + 1, key.indexOf(']'));
                for (var part : client.split("\\.", -1)) {
                    if (!identifier(part)) {
                        return null;
                    }
                }
            }
            return external(value);
        }
        var route = ROUTE.matcher(name);
        if (!route.matches()) {
            return null;
        }
        return switch (route.group(1)) {
            case "id" -> logicalName(value);
            case "uri" -> {
                for (var prefix : List.of("lb://", "lb:ws://", "lb:wss://")) {
                    if (value.regionMatches(true, 0, prefix, 0, prefix.length())) {
                        int end = value.endsWith("/") ? value.length() - 1 : value.length();
                        yield end > prefix.length()
                                ? logicalName(value.substring(prefix.length(), end)) : null;
                    }
                }
                yield external(value);
            }
            default -> predicate(key, value, source);
        };
    }

    /**
     * 仅为白名单匹配消去宽松绑定的分隔符。返回值不能作为原始映射键。
     *
     * @param text 待匹配的键或标识
     * @return 无大小写与连接符差异的拼写
     */
    private static String uniform(String text) {
        return text.toLowerCase(Locale.ROOT).replace("-", "").replace("_", "");
    }

    /**
     * 限定可被服务名引用的属性。框架保留空间必须完整命中，业务键另行排除敏感命名。
     *
     * @param key 本地属性名或占位符内的属性引用
     * @return 是否只代表可公开的服务标识
     */
    private static boolean serviceProperty(String key) {
        var name = uniform(key);
        return switch (name) {
            case "spring.application.name", "spring.cloud.nacos.discovery.service",
                 "spring.cloud.consul.discovery.servicename",
                 "spring.cloud.config.discovery.serviceid" -> true;
            default -> !name.startsWith("spring.") && !name.startsWith("feign.")
                    && SERVICE_PROPERTY.matcher(name).matches()
                    && !PRIVATE.matcher(name.replace(".", "")).find()
                    && !name.matches(".*(?:key|pin|jwt|salt)\\..*")
                    && !name.matches(".*\\b(pass|pem|dsn|user|host|url|ip|env)\\..*");
        };
    }

    /**
     * 只允许短逻辑名，禁止把看似服务标识的凭据和任意主机地址当成静态目标。
     *
     * @param value 待检查的服务名、路由名或回退名称
     * @return 是否允许在本地索引中使用
     */
    private static boolean identifier(String value) {
        return value.length() <= 96 && IDENTIFIER.matcher(value).matches()
                && !privateSegment(value);
    }

    /**
     * 路径中可能含有固定认证片段，必须逐段检查凭据前缀而非只看完整路径的开头。
     *
     * @param value 不含斜杠的标识或单个路径片段
     * @return 疑似访问令牌或敏感标识时返回 true
     */
    private static boolean privateSegment(String value) {
        return PRIVATE.matcher(uniform(value)).find()
                || value.matches("(?i)sk[-_].*|[a-z0-9]{32,}|key|pin|pass|jwt|pem|dsn|salt");
    }

    /**
     * 仅转交简单的本地服务引用及安全回退名。环境变量、嵌套表达式和任意属性一律不展开。
     *
     * @param value 配置中的服务名部分，不得包含传输协议或地址
     * @return 安全字面量或带本地引用的候选，无法确认时返回 null
     */
    private static Map<String, Object> logicalName(String value) {
        if (identifier(value)) {
            return Map.of("kind", "Name", "value", value);
        }
        if (!value.startsWith("${") || !value.endsWith("}") || value.length() > 256) {
            return null;
        }
        var parts = value.substring(2, value.length() - 1).split(":", 2);
        if (!serviceProperty(parts[0])) {
            return null;
        }
        if (parts.length == 1) {
            return Map.of("kind", "Name", "reference", parts[0]);
        }
        return identifier(parts[1])
                ? Map.of("kind", "Name", "reference", parts[0], "value", parts[1]) : null;
    }

    /**
     * 只标记给定了静态直连地址，不提取主机、端口、路径或用户信息。
     *
     * @param value 原始目标，仅在当前进程内判别
     * @return 固定的直连标记，协议未知或目标动态时返回 null
     */
    private static Map<String, Object> external(String value) {
        return !shape(value).equals("placeholder") && !value.contains("{{")
                && value.matches("(?i)(?:https?|wss?)://\\S+")
                ? Map.of("kind", "External") : null;
    }

    /**
     * 支持快捷和展开的路径、方法谓词。不得因其他谓词的参数恰好形似路径而回传其内容。
     *
     * @param key 谓词属性全名
     * @param value 快捷表达式或展开形式中的具体参数
     * @param source 当前 Boot 文档，绝不跨来源配对谓词与参数
     * @return 有界的静态路径或方法集合，混入不安全片段时整项返回 null
     */
    private static Map<String, Object> predicate(
            String key, String value, OriginTrackedMapPropertySource source
    ) {
        String kind;
        String arguments;
        int end = key.lastIndexOf("].");
        if (key.endsWith("]") && !uniform(key).contains("].args.")) {
            int equals = value.indexOf('=');
            if (equals < 1) {
                return null;
            }
            kind = value.substring(0, equals).strip();
            arguments = value.substring(equals + 1);
        } else {
            if (end < 0) {
                return null;
            }
            var type = source.getProperty(key.substring(0, end + 2) + "name");
            if (type == null) {
                return null;
            }
            kind = type.toString();
            var argument = uniform(key.substring(end + 2));
            boolean path = kind.equals("Path") && argument.matches("args\\.patterns(?:\\[\\d+])?");
            boolean method =
                    kind.equals("Method") && argument.matches("args\\.methods(?:\\[\\d+])?");
            if (!path && !method && !argument.matches("args\\.genkey\\d+")) {
                return null;
            }
            arguments = value;
        }
        if (!kind.equals("Path") && !kind.equals("Method")) {
            return null;
        }
        var values = new ArrayList<String>();
        var parts = arguments.split(",", -1);
        for (int index = 0; index < parts.length && parts.length <= 32; index++) {
            var part = parts[index].strip();
            if (kind.equals("Path")) {
                if (index > 0 && index == parts.length - 1
                        && (part.equalsIgnoreCase("true") || part.equalsIgnoreCase("false"))) {
                    continue;
                }
                if (part.isEmpty() || part.length() > 256 || !PATH.matcher(part).matches()) {
                    return null;
                }
                for (var segment : part.split("/")) {
                    if (privateSegment(segment)) {
                        return null;
                    }
                }
            } else if (!Set.of(
                    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS",
                    "TRACE", "CONNECT"
            ).contains(part)) {
                return null;
            }
            values.add(part);
        }
        return values.isEmpty() ? null : Map.of("kind", kind, "values", values);
    }

    /**
     * 使用 Boot 内置转换器验证静态标量。密文、构建过滤标记和占位符需要外部上下文，
     * 按未知处理。失败时只传目标类型，不传异常或原始内容。
     *
     * @param scalar 由 Boot 安全加载的标量
     * @param shape 协议中的标量类别
     * @return 内置转换器明确拒绝的目标类型简单名，未知或全部通过时为空列表
     */
    private static List<String> invalidTypes(Object scalar, String shape) {
        var text = scalar.toString().strip();
        if (shape.equals("empty") || shape.equals("placeholder")
                || text.contains("{{") || text.startsWith("ENC(") || text.startsWith("{cipher}")
                || text.startsWith("$") || text.indexOf('@') != text.lastIndexOf('@')) {
            return List.of();
        }
        var service = ApplicationConversionService.getSharedInstance();
        var invalid = new ArrayList<String>();
        for (var target : SCALARS) {
            // YAML 数值到数值应保留原始类型。若没有直达转换器，再按配置文本判断。
            var input = service.canConvert(scalar.getClass(), target) ? scalar : scalar.toString();
            try {
                service.convert(input, target);
            } catch (ConversionFailedException rejected) {
                invalid.add(target.getSimpleName());
            }
        }
        return invalid;
    }

    /**
     * 区分简单标量与必须由应用环境求值的表达式，不执行转换服务或 SpEL。
     *
     * @param value 去掉首尾空白后的属性值
     * @return 协议定义的值类别
     */
    private static String shape(String value) {
        if (value.isEmpty()) {
            return "empty";
        }
        if (value.contains("${") || value.contains("#{")) {
            return "placeholder";
        }
        if (value.equalsIgnoreCase("true") || value.equalsIgnoreCase("false")) {
            return "boolean";
        }
        if (value.matches("[+-]?\\d+")) {
            return "integer";
        }
        return value.matches("[+-]?(?:\\d+\\.?\\d*|\\.\\d+)(?:[eE][+-]?\\d+)?")
                ? "number" : "string";
    }

    /**
     * 按当前模块建立只读编译任务，禁用注解处理、隐式编译和磁盘源文件搜索。
     *
     * @param snapshots 本次请求中的 Java 文件，按宿主编号索引
     * @param group 当前模块的文件归属及依赖可见范围
     * @throws IOException 无法读取受信任的服务依赖或关闭编译器资源时抛出
     */
    private void analyze(Map<Integer, Source> snapshots, Group group) throws IOException {
        var compiler = ToolProvider.getSystemJavaCompiler();
        var units = new ArrayList<JavaFileObject>();
        var files = new HashMap<URI, Text>();
        for (int id : group.visible) {
            var snapshot = snapshots.get(id);
            if (snapshot == null) {
                continue;
            }
            var file = snapshot.file();
            units.add(file);
            files.put(file.toUri(), new Text(snapshot));
        }
        try (var manager = compiler.getStandardFileManager(
                diagnostic -> {
                }, null, UTF_8
        )) {
            manager.setLocationFromPaths(
                    StandardLocation.CLASS_PATH,
                    List.of(Path.of(System.getProperty("java.class.path")))
            );
            manager.setLocationFromPaths(StandardLocation.SOURCE_PATH, List.of());
            var task = (JavacTask) compiler.getTask(
                    Writer.nullWriter(), manager, diagnostic -> {
                    }, List.of("-proc:none", "-implicit:none"), null, units
            );
            // 缺失项目依赖时 analyze 的返回值可能为空，已归属的源码声明仍可从树中恢复。
            var roots = task.parse();
            var trees = Trees.instance(task);
            task.analyze();
            var symbols = new Symbols(trees, files, group.own);
            for (var root : roots) {
                if (!group.own.contains(files.get(root.getSourceFile().toUri()).source.id)) {
                    continue;
                }
                var path = new TreePath(root);
                for (var declaration : root.getTypeDecls()) {
                    if (trees.getElement(new TreePath(
                            path,
                            declaration
                    )) instanceof TypeElement type) {
                        symbols.visit(type);
                    }
                }
            }
        }
    }

    /**
     * 符号分析局限于本次任务，禁止通过反射加载项目中的类型。
     *
     * @author refinex
     */
    private final class Symbols {
        /**
         * 用全限定名称排除项目内同名注解。
         */
        private static final String BOOT = "org.springframework.boot.context.properties.";

        /**
         * 只接受框架提供的注解及其可重复容器。
         */
        private static final String PROPERTY_SOURCE =
                "org.springframework.context.annotation.PropertySource";

        /**
         * 反查编译器已解析的声明，避免从源码字符串猜测关联。
         */
        private final Trees trees;

        /**
         * 仅映射本次允许读取的文件。
         */
        private final Map<URI, Text> files;

        /**
         * 依赖源码仅供解析常量和类型，避免在不同模块中重复报告声明。
         */
        private final Set<Integer> own;

        /**
         * 每个编译单元只分析一次，与应用类加载器隔离。
         *
         * @param trees 已完成语法解析的编译器树
         * @param files 经宿主授权的内存快照
         * @param own 允许对外报告位置的本模块文件编号
         */
        Symbols(Trees trees, Map<URI, Text> files, Set<Integer> own) {
            this.trees = trees;
            this.files = files;
            this.own = own;
        }

        /**
         * 只遍历类型成员、方法和形参，排除方法体、局部类型及合成访问器。
         *
         * @param declaration 当前源码声明
         */
        void visit(Element declaration) {
            for (var annotation : declaration.getAnnotationMirrors()) {
                try {
                    handle(declaration, annotation);
                } catch (RuntimeException incomplete) {
                    omitted++;
                }
            }
            if (declaration instanceof TypeElement type) {
                for (var member : type.getEnclosedElements()) {
                    if ((member instanceof TypeElement || member instanceof ExecutableElement
                            || member.getKind().isField()) && trees.getPath(member) != null) {
                        visit(member);
                    }
                }
            } else if (declaration instanceof ExecutableElement method) {
                for (var parameter : method.getParameters()) {
                    if (trees.getPath(parameter) != null) {
                        visit(parameter);
                    }
                }
            }
        }

        /**
         * 根据注解类型和已折叠的编译期常量提取配置使用点。
         *
         * @param owner 声明注解的字段、形参、工厂方法或类型
         * @param annotation 编译器已解析的注解
         */
        private void handle(Element owner, AnnotationMirror annotation) {
            var value = attribute(annotation, "value");
            switch (qualified(annotation)) {
                case BOOT + "ConfigurationProperties" -> {
                    var prefix = prefix(annotation);
                    if (prefix == null) {
                        omitted++;
                        return;
                    }
                    var type = owner instanceof ExecutableElement method
                            ? method.getReturnType() : owner.asType();
                    if (!prefix.isEmpty()) {
                        binding(
                                prefix,
                                "Prefix",
                                type,
                                site(owner, trees.getTree(owner, annotation))
                        );
                    }
                    if (type instanceof DeclaredType declared
                            && declared.asElement() instanceof TypeElement target) {
                        fields(target, prefix, new HashSet<>());
                    }
                }
                case BOOT + "EnableConfigurationProperties" -> {
                    var location = site(owner, trees.getTree(owner, annotation));
                    for (var entry : array(value)) {
                        if (entry instanceof AnnotationValue item
                                && item.getValue() instanceof DeclaredType declared
                                && declared.asElement() instanceof TypeElement type) {
                            for (var nested : type.getAnnotationMirrors()) {
                                if (qualified(nested).equals(BOOT + "ConfigurationProperties")) {
                                    var key = prefix(nested);
                                    if (key != null && !key.isEmpty()) {
                                        binding(key, "Enable", declared, location);
                                    }
                                }
                            }
                        } else {
                            omitted++;
                        }
                    }
                }
                case "org.springframework.beans.factory.annotation.Value" -> {
                    if (!(owner instanceof VariableElement variable)
                            || !(value instanceof String expression) || expression.contains("#{")) {
                        omitted++;
                        return;
                    }
                    var location = site(owner, trees.getTree(owner, annotation));
                    int cursor = 0;
                    while ((cursor = expression.indexOf("${", cursor)) >= 0) {
                        int start = cursor + 2;
                        int end = start;
                        while (end < expression.length()
                                && ":}".indexOf(expression.charAt(end)) < 0) {
                            end++;
                        }
                        var key = expression.substring(start, end);
                        if (end < expression.length() && KEY.matcher(key).matches()
                                && (cursor == 0 || expression.charAt(cursor - 1) != '\\')
                                && expression.indexOf('}', end) >= 0) {
                            binding(key, "Value", variable.asType(), location);
                        } else {
                            omitted++;
                        }
                        cursor = start;
                    }
                }
                case PROPERTY_SOURCE ->
                        resource(annotation, site(owner, trees.getTree(owner, annotation)));
                case PROPERTY_SOURCE + "s" -> {
                    var locations = resourceLocations(owner);
                    int index = 0;
                    for (var entry : array(value)) {
                        if (entry instanceof AnnotationValue item
                                && item.getValue() instanceof AnnotationMirror nested
                                && qualified(nested).equals(PROPERTY_SOURCE)) {
                            var location = index < locations.size() ? locations.get(index++)
                                    : site(owner, trees.getTree(owner, annotation));
                            resource(nested, location);
                        }
                    }
                }
            }
        }

        /**
         * 编译器为重复注解合成的容器没有独立范围，按语法顺序找回每个原始使用点。
         *
         * @param owner 声明属性源的类型
         * @return 单个属性源注解的范围，显式容器由调用方定位
         */
        private List<Map<String, Object>> resourceLocations(Element owner) {
            var result = new ArrayList<Map<String, Object>>();
            if (trees.getTree(owner) instanceof ClassTree type) {
                var path = trees.getPath(owner);
                for (var annotation : type.getModifiers().getAnnotations()) {
                    var target = trees.getTypeMirror(TreePath.getPath(path, annotation));
                    if (target != null && target.toString().equals(PROPERTY_SOURCE)) {
                        result.add(site(owner, annotation));
                    }
                }
            }
            return result;
        }

        /**
         * 仅声明静态类路径资源。自定义加载器、编码和动态路径需要运行时信息。
         *
         * @param annotation 真实的 Spring 属性源注解
         * @param location 使用处的导航范围
         */
        private void resource(AnnotationMirror annotation, Map<String, Object> location) {
            if (attribute(annotation, "factory") != null
                    || attribute(annotation, "encoding") != null) {
                omitted++;
                return;
            }
            for (var entry : array(attribute(annotation, "value"))) {
                if (entry instanceof AnnotationValue item && item.getValue() instanceof String path
                        && path.length() <= 512 && !path.contains("..")
                        && path.matches("classpath:/?(?:[\\w.-]+/)*[\\w.-]+\\.properties")) {
                    var name = path.substring("classpath:".length());
                    sources.add(Map.of(
                            "name", name.startsWith("/") ? name.substring(1) : name,
                            "site", location
                    ));
                } else {
                    omitted++;
                }
            }
        }

        /**
         * 按实际类型递归处理配置字段，限制环形引用和重复嵌套产生的组合数量。
         *
         * @param type 当前可见的配置类型
         * @param prefix 由父字段组成的属性前缀
         * @param path 仅在当前递归分支内去重的类型
         */
        private void fields(TypeElement type, String prefix, Set<TypeElement> path) {
            var declaration = trees.getPath(type);
            if (declaration == null
                    || !own.contains(files.get(declaration.getCompilationUnit()
                    .getSourceFile().toUri()).source.id)
                    || type.getKind() == javax.lang.model.element.ElementKind.ENUM) {
                return;
            }
            if (path.size() >= 16 || !path.add(type)) {
                omitted++;
                return;
            }
            for (var field : ElementFilter.fieldsIn(type.getEnclosedElements())) {
                if (bindings.size() >= 16384) {
                    omitted++;
                    break;
                }
                if (field.getModifiers().contains(Modifier.STATIC)
                        || !(trees.getTree(field) instanceof VariableTree tree)) {
                    continue;
                }
                var name = DataObjectPropertyName.toDashedForm(field.getSimpleName().toString());
                var key = prefix.isEmpty() ? name : prefix + "." + name;
                binding(key, "Field", field.asType(), site(field, tree));
                if (field.asType() instanceof DeclaredType declared
                        && declared.asElement() instanceof TypeElement nested) {
                    fields(nested, key, path);
                }
            }
            path.remove(type);
        }

        /**
         * 返回未附带类型注解值的签名，无法解析的类型保留为空。
         *
         * @param key 真实属性路径或前缀
         * @param kind 注解或字段的使用类别
         * @param type 编译器解析的声明类型
         * @param location 编辑器导航范围
         */
        private void binding(
                String key, String kind, TypeMirror type, Map<String, Object> location
        ) {
            if (!KEY.matcher(key).matches()) {
                omitted++;
                return;
            }
            var row = new LinkedHashMap<String, Object>();
            row.put("key", key);
            row.put("kind", kind);
            row.put("site", location);
            var signature = type.toString();
            row.put(
                    "ty",
                    type.getKind() == TypeKind.ERROR || signature.contains("@") ? null : signature
            );
            bindings.add(row);
        }

        /**
         * 只承认受信任类路径中解析出的 Spring 注解，排除伪造声明和错误符号。
         *
         * @param annotation 使用处的注解
         * @return 注解全限定名称，来源未确认时为空串
         */
        private String qualified(AnnotationMirror annotation) {
            var type = annotation.getAnnotationType();
            return type.getKind() == TypeKind.ERROR || trees.getPath(type.asElement()) != null
                    ? "" : type.toString();
        }

        /**
         * 处理两个互为别名的前缀属性。显式冲突或非常量值均不猜测。
         *
         * @param annotation 配置属性注解
         * @return 经 Boot 校验的前缀，默认返回空串，无法确定时返回空值
         */
        private static String prefix(AnnotationMirror annotation) {
            var prefix = attribute(annotation, "prefix");
            var value = attribute(annotation, "value");
            if (prefix != null && value != null && !prefix.equals(value)) {
                return null;
            }
            var selected = prefix != null ? prefix : value;
            if (selected == null) {
                return "";
            }
            return selected instanceof String name && ConfigurationPropertyName.isValid(name)
                    && KEY.matcher(name).matches() ? name : null;
        }

        /**
         * 保留常量的编译器类型，不将类字面量或错误节点转换为字符串。
         *
         * @param annotation 目标注解
         * @param name 所需的显式属性名称
         * @return 已解析常量，未声明时为空值
         */
        private static Object attribute(AnnotationMirror annotation, String name) {
            for (var entry : annotation.getElementValues().entrySet()) {
                if (entry.getKey().getSimpleName().contentEquals(name)) {
                    return entry.getValue().getValue();
                }
            }
            return null;
        }

        /**
         * 只处理编译器成功归属的数组属性。
         *
         * @param value 注解常量
         * @return 常量元素，无法解析为数组时为空列表
         */
        private static List<?> array(Object value) {
            return value instanceof List<?> list ? list : List.of();
        }

        /**
         * 多个变量共用一段类型声明，后续变量要从上一声明的逗号之后查找。
         *
         * @param owner 当前变量的编译器声明
         * @param field 变量语法树
         * @param end 当前声明末尾
         * @param content 本文件完整文本
         * @return 跳过注释和空白后的候选偏移，无法可靠分词时返回负数
         */
        private int identifier(Element owner, VariableTree field, int end, String content) {
            var path = trees.getPath(owner);
            var unit = path.getCompilationUnit();
            var positions = trees.getSourcePositions();
            int offset = (int) positions.getEndPosition(unit, field.getType());
            if (path.getParentPath().getLeaf() instanceof ClassTree type) {
                for (var sibling : type.getMembers()) {
                    if (sibling == field) {
                        break;
                    }
                    if (sibling instanceof VariableTree
                            && positions.getStartPosition(unit, sibling)
                            == positions.getStartPosition(unit, field)) {
                        offset = Math.max(offset, (int) positions.getEndPosition(unit, sibling));
                    }
                }
            }
            int start = offset;
            while (offset >= 0 && offset < end) {
                if (Character.isWhitespace(content.charAt(offset))) {
                    offset++;
                } else if (content.startsWith("/*", offset)) {
                    int close = content.indexOf("*/", offset + 2);
                    if (close < 0 || close >= end) {
                        return -1;
                    }
                    offset = close + 2;
                } else if (content.startsWith("//", offset)) {
                    while (offset < end && content.charAt(offset) != '\n'
                            && content.charAt(offset) != '\r') {
                        offset++;
                    }
                } else {
                    break;
                }
            }
            return start < 0 || content.substring(start, offset).contains("\\u") ? -1 : offset;
        }

        /**
         * 从编译单元解析注解或字段名位置。仅当类型后的首个标识符吻合时缩小字段范围。
         *
         * @param owner 持有语法节点的声明
         * @param tree 注解或字段语法树
         * @return 原始内存文件的 UTF-16 位置
         * @throws IllegalArgumentException 缺少可靠的语法范围时抛出
         */
        private Map<String, Object> site(Element owner, Tree tree) {
            var unit = trees.getPath(owner).getCompilationUnit();
            var text = files.get(unit.getSourceFile().toUri());
            var positions = trees.getSourcePositions();
            int start = (int) positions.getStartPosition(unit, tree);
            int end = (int) positions.getEndPosition(unit, tree);
            if (tree instanceof VariableTree field) {
                var name = field.getName().toString();
                var content = text.source.content;
                int offset = identifier(owner, field, end, content);
                if (offset >= start && offset + name.length() <= end
                        && content.startsWith(name, offset)
                        && (offset + name.length() == end || !Character.isJavaIdentifierPart(
                        content.codePointAt(offset + name.length())))) {
                    start = offset;
                    end = start + name.length();
                }
            }
            return text.site(start, end);
        }
    }
}
