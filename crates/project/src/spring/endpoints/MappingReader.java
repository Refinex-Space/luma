import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import com.google.gson.JsonParser;
import com.sun.source.tree.AssignmentTree;
import com.sun.source.tree.BlockTree;
import com.sun.source.tree.ClassTree;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.IdentifierTree;
import com.sun.source.tree.LineMap;
import com.sun.source.tree.MemberSelectTree;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TreeScanner;
import com.sun.source.util.Trees;
import org.springframework.web.bind.annotation.RequestMethod;
import org.springframework.web.servlet.mvc.method.RequestMappingInfo;

import javax.lang.model.SourceVersion;
import javax.lang.model.element.AnnotationMirror;
import javax.lang.model.element.AnnotationValue;
import javax.lang.model.element.Element;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.type.DeclaredType;
import javax.lang.model.type.ExecutableType;
import javax.lang.model.type.TypeKind;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.util.ElementFilter;
import javax.lang.model.util.Elements;
import javax.lang.model.util.Types;
import javax.tools.JavaFileObject;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.Writer;
import java.net.URI;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collection;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.stream.Stream;

import static java.nio.charset.StandardCharsets.UTF_8;

/**
 * 隔离分析宿主提供的源码快照，只使用 Spring Tools 随附的 MVC 条件实现。
 *
 * @author refinex
 */
public final class MappingReader {
    /**
     * Spring Web 注解的包名，用于核对编译器解析后的声明。
     */
    private static final String WEB = "org.springframework.web.bind.annotation.";

    /**
     * 组合映射最终指向的元注解。
     */
    private static final String MAPPING = WEB + "RequestMapping";

    /**
     * 交互协议显式保留可空字段。
     */
    private static final Gson JSON = new GsonBuilder().serializeNulls().create();

    /**
     * 单个模块的编译树和声明位置。
     */
    private final Trees trees;

    /**
     * 按声明身份解析重写关系，避免按方法名匹配重载。
     */
    private final Elements elements;

    /**
     * 将继承的泛型签名代入控制器的类型参数。
     */
    private final Types types;

    /**
     * 只记录被宿主授权的内存文件，位置不得指向外部符号。
     */
    private final Map<URI, Source> sources;

    /**
     * 已确认映射的输出，跨模块汇总。
     */
    private final List<Map<String, Object>> endpoints;

    /**
     * 当前组无法静态确定的控制器或映射计数。
     */
    private int omitted;

    /**
     * 保存一次分析的编译器上下文，避免不同模块的同名类型互相影响。
     *
     * @param task 已完成语义分析的任务
     * @param sources 当前组源码
     * @param endpoints 所有模块的已确认结果
     */
    private MappingReader(
            JavacTask task, Map<URI, Source> sources,
            List<Map<String, Object>> endpoints
    ) {
        trees = Trees.instance(task);
        elements = task.getElements();
        types = task.getTypes();
        this.sources = sources;
        this.endpoints = endpoints;
    }

    /**
     * 宿主将源码快照编号作为唯一文件标识，文件名只供编译器判断声明合法性。
     *
     * @param id 跨组文件号
     * @param name 不含目录的 Java 文件名
     * @param content 源文件内容
     * @param controllers 宿主选中的控制器全限定名
     * @author refinex
     */
    private record Source(int id, String name, String content, List<String> controllers) {
        /**
         * 构建只读内存文件，避免将源码路径交给文件系统。
         *
         * @return 本次编译可读取的快照
         */
        JavaFileObject file() {
            var safeName = name.endsWith(".java")
                    && SourceVersion.isIdentifier(name.substring(0, name.length() - 5))
                    ? name : "Source.java";
            var uri = URI.create("mem:///" + id + "/" + safeName);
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
     * 读入各组种子，按需请求依赖声明，最后一次性发送结果。
     *
     * @param args 启动器保留参数
     * @throws IOException 标准输入断开或编译器无法读取受信依赖时抛出
     */
    public static void main(String[] args) throws IOException {
        var input = new BufferedReader(new InputStreamReader(System.in, UTF_8));
        var groups = JsonParser.parseString(input.readLine())
                .getAsJsonObject()
                .getAsJsonArray("groups");
        var endpoints = new ArrayList<Map<String, Object>>();
        int omitted = 0;
        for (int group = 0; group < groups.size(); group++) {
            var seeds = JSON.fromJson(
                    groups.get(group).getAsJsonObject().get("sources"),
                    Source[].class
            );
            if (seeds.length > 0) {
                omitted += analyze(input, group, seeds, endpoints);
            }
        }
        send(Map.of("endpoints", endpoints, "omitted", omitted));
    }

    /**
     * 按 UTF-8 行协议写出消息并立即解除对端的读等待。
     *
     * @param message 依赖请求或分析结果
     * @throws IOException 标准输出通道关闭时抛出
     */
    private static void send(Object message) throws IOException {
        System.out.write((JSON.toJson(message) + "\n").getBytes(UTF_8));
        System.out.flush();
    }

    /**
     * 在语法阶段补齐依赖后才做符号归属分析，禁止注解处理和代码生成。
     *
     * @param input 宿主的依赖答复通道
     * @param group 模块序号
     * @param seeds 初始控制器文件
     * @param endpoints 汇总各组结果的列表
     * @return 无法静态确定的声明数
     * @throws IOException 无法读取依赖文件或答复通道时抛出
     */
    private static int analyze(
            BufferedReader input, int group, Source[] seeds,
            List<Map<String, Object>> endpoints
    ) throws IOException {
        var compiler = ToolProvider.getSystemJavaCompiler();
        var sources = new LinkedHashMap<URI, Source>();
        var units = new ArrayList<JavaFileObject>();
        var requested = new HashSet<String>();
        Source[] batch = seeds;
        try (var files = compiler.getStandardFileManager(
                diagnostic -> {
                }, null, UTF_8
        )) {
            files.setLocationFromPaths(
                    StandardLocation.CLASS_PATH,
                    List.of(Path.of(System.getProperty("java.class.path")))
            );
            // 显式空路径禁止 javac 回退到类路径或当前目录搜索源码。
            files.setLocationFromPaths(StandardLocation.SOURCE_PATH, List.of());
            for (int round = 0; ; round++) {
                for (var source : batch) {
                    var file = source.file();
                    if (sources.putIfAbsent(file.toUri(), source) == null) {
                        units.add(file);
                    }
                }
                var task = (JavacTask) compiler.getTask(
                        Writer.nullWriter(), files, diagnostic -> {
                        },
                        List.of("-proc:none", "-implicit:none"), null, units
                );
                var candidates = new LinkedHashSet<String>();
                for (var unit : task.parse()) {
                    new Dependencies(unit, candidates).scan(unit.getTypeDecls(), null);
                }
                candidates.removeAll(requested);
                if (!candidates.isEmpty() && round < 6) {
                    var need = candidates.stream().limit(1024).toList();
                    requested.addAll(need);
                    send(Map.of("group", group, "need", need));
                    batch = JSON.fromJson(
                            JsonParser.parseString(input.readLine())
                                    .getAsJsonObject().get("sources"), Source[].class
                    );
                    if (batch.length > 0 || candidates.size() > need.size()) {
                        continue;
                    }
                }
                task.analyze();
                var reader = new MappingReader(task, sources, endpoints);
                for (var seed : seeds) {
                    for (var name : seed.controllers) {
                        try {
                            reader.controller(seed, name);
                        } catch (RuntimeException invalidDeclaration) {
                            reader.omitted++;
                        }
                    }
                }
                return reader.omitted;
            }
        }
    }

    /**
     * 仅从注解、父类型和常量表达式提出依赖候选，解析结果由语义分析核验。
     *
     * @author refinex
     */
    private static final class Dependencies extends TreeScanner<Void, Void> {
        /**
         * 普通或静态导入对应的声明类型。
         */
        private final Map<String, String> imports = new HashMap<>();

        /**
         * 当前包和星号导入的限定前缀。
         */
        private final List<String> prefixes = new ArrayList<>();

        /**
         * 交给宿主按模块依赖关系查找的类型名。
         */
        private final Set<String> candidates;

        /**
         * 将单个编译单元的导入限制在本文件内。
         *
         * @param unit 尚未归属符号的编译单元
         * @param candidates 本轮待请求的候选名
         */
        Dependencies(CompilationUnitTree unit, Set<String> candidates) {
            this.candidates = candidates;
            prefixes.add(unit.getPackageName() == null ? "" : unit.getPackageName() + ".");
            for (var entry : unit.getImports()) {
                var name = entry.getQualifiedIdentifier().toString();
                int separator = name.lastIndexOf('.');
                if (separator <= 0) {
                    continue;
                }
                var owner = name.substring(0, separator);
                var simple = name.substring(separator + 1);
                if (!simple.equals("*")) {
                    imports.put(simple, entry.isStatic() ? owner : name);
                } else if (entry.isStatic()) {
                    add(owner);
                } else {
                    prefixes.add(owner + ".");
                }
            }
        }

        /**
         * 跳过平台和已由受信类路径提供的类型。
         *
         * @param name 待核实的类型名
         */
        private void add(String name) {
            if (name.length() <= 512 && candidates.size() < 6 * 1024
                    && !name.startsWith("java.") && !name.startsWith("javax.")
                    && !name.startsWith("jakarta.") && !name.startsWith("org.springframework.")
                    && SourceVersion.isName(name)) {
                candidates.add(name);
            }
        }

        /**
         * 只访问声明相关树，方法体中的局部引用不触发依赖请求。
         *
         * @param tree 当前语法节点
         * @param unused 扫描器无额外状态
         * @return 无聚合值
         */
        @Override
        public Void scan(Tree tree, Void unused) {
            switch (tree) {
                case ClassTree type -> {
                    scan(type.getModifiers(), null);
                    scan(type.getExtendsClause(), null);
                    scan(type.getImplementsClause(), null);
                    scan(type.getMembers(), null);
                }
                case MethodTree method -> {
                    scan(method.getModifiers(), null);
                    scan(method.getDefaultValue(), null);
                    method.getParameters()
                            .forEach(parameter -> scan(parameter.getModifiers(), null));
                }
                case BlockTree ignored -> {
                    // 静态初始化块与实例初始化块不提供编译期常量。
                }
                case VariableTree variable -> {
                    if (variable.getModifiers().getFlags().contains(Modifier.FINAL)
                            || variable.getType() instanceof IdentifierTree name
                            && name.getName().contentEquals("String")) {
                        scan(variable.getInitializer(), null);
                    }
                }
                case AssignmentTree assignment -> scan(assignment.getExpression(), null);
                case IdentifierTree identifier -> {
                    var simple = identifier.getName().toString();
                    if (imports.containsKey(simple)) {
                        add(imports.get(simple));
                    } else if (!simple.equals("Override") && !simple.equals("Deprecated")
                            && !simple.equals("String")) {
                        prefixes.forEach(prefix -> add(prefix + simple));
                    }
                }
                case MemberSelectTree member -> {
                    var name = member.toString();
                    if (name.startsWith("org.springframework.") || name.startsWith("java.")) {
                        return null;
                    }
                    if (!name.isEmpty() && Character.isLowerCase(name.codePointAt(0))) {
                        add(name);
                    }
                    scan(member.getExpression(), null);
                }
                case null, default -> super.scan(tree, unused);
            }
            return null;
        }
    }

    /**
     * 保留控制器、方法或形参上的实际注解，以及直到指定 Spring 注解的声明链。
     *
     * @param owner 提供注解的源码声明
     * @param chain 从使用处到目标元注解的有序路径
     * @author refinex
     */
    private record Match(Element owner, List<AnnotationMirror> chain) {
        /**
         * 按使用处优先的规则合并显式属性，未标别名的组合属性不透传。
         *
         * @return 以目标注解的属性名为键的编译期常量
         * @throws IllegalArgumentException 同一别名被赋予冲突值时抛出
         */
        Map<String, List<String>> attributes() {
            var result = new HashMap<String, List<String>>();
            for (int index = 0; index < chain.size(); index++) {
                var annotation = chain.get(index);
                var level = new HashMap<String, List<String>>();
                if (index < chain.size() - 1 && !annotation.getAnnotationType()
                        .toString()
                        .startsWith(WEB)) {
                    var type = annotation.getAnnotationType().asElement();
                    for (var member : ElementFilter.methodsIn(type.getEnclosedElements())) {
                        if (member.getDefaultValue() == null || annotation.getElementValues()
                                .containsKey(member)) {
                            continue;
                        }
                        var target = target(index, member, new HashSet<>());
                        if (target != null) {
                            var defaults = strings(member.getDefaultValue());
                            if (!defaults.isEmpty() && !defaults.equals(List.of(""))) {
                                level.put(target, defaults);
                            }
                        }
                    }
                }
                for (var entry : annotation.getElementValues().entrySet()) {
                    var target = target(index, entry.getKey(), new HashSet<>());
                    if (target != null) {
                        var values = strings(entry.getValue());
                        var previous = level.putIfAbsent(target, values);
                        if (previous != null && !previous.equals(values)) {
                            throw new IllegalArgumentException();
                        }
                    } else if (chain.getLast().getAnnotationType().toString().equals(MAPPING)) {
                        // 旧版 Spring 会对部分同名属性作隐式覆盖，不能据此断言映射条件。
                        throw new IllegalArgumentException();
                    }
                }
                level.forEach(result::putIfAbsent);
            }
            return result;
        }

        /**
         * 只沿编译器确认的 AliasFor 目标转发属性，支持跨多层组合注解的别名。
         *
         * @param index 所在注解的层次
         * @param attribute 当前属性声明
         * @param visited 已处理的属性，用于终止环
         * @return 最终属性名，非映射属性返回空值
         */
        private String target(int index, ExecutableElement attribute, Set<Element> visited) {
            var name = attribute.getSimpleName().toString();
            if (index == chain.size() - 1) {
                if (!name.equals("value")) {
                    return name;
                }
                return chain.getLast()
                        .getAnnotationType()
                        .toString()
                        .equals(MAPPING) ? "path" : "name";
            }
            if (!visited.add(attribute)) {
                return null;
            }
            for (var annotation : attribute.getAnnotationMirrors()) {
                if (!annotation.getAnnotationType().toString().equals(
                        "org.springframework.core.annotation.AliasFor")) {
                    continue;
                }
                var nextType = chain.get(index).getAnnotationType().toString();
                var nextName = name;
                for (var entry : annotation.getElementValues().entrySet()) {
                    var value = entry.getValue().getValue().toString();
                    switch (entry.getKey().getSimpleName().toString()) {
                        case "annotation" -> nextType = value;
                        case "attribute", "value" -> nextName = value;
                    }
                }
                for (int next = index; next < chain.size(); next++) {
                    var type = chain.get(next).getAnnotationType();
                    if (type.toString().equals(nextType)) {
                        for (var member : ElementFilter.methodsIn(type.asElement()
                                .getEnclosedElements())) {
                            if (member.getSimpleName().contentEquals(nextName)) {
                                return target(next, member, visited);
                            }
                        }
                    }
                }
            }
            return null;
        }
    }

    /**
     * 读取 javac 已折叠的注解常量，包括数组及枚举成员。
     *
     * @param value 属性的编译期值
     * @return 保留顺序的字符串表示
     * @throws IllegalArgumentException 无法解析常量时抛出，避免退化为无条件映射
     */
    private static List<String> strings(AnnotationValue value) {
        return switch (value.getValue()) {
            case List<?> values -> values.stream()
                    .flatMap(item -> strings((AnnotationValue) item).stream()).toList();
            case VariableElement member -> List.of(member.getSimpleName().toString());
            case Boolean flag -> List.of(flag.toString());
            case String text when !text.equals("<error>") -> List.of(text);
            default -> throw new IllegalArgumentException();
        };
    }

    /**
     * 从具体声明向父声明查找可见注解，同一层存在多种映射时保守跳过。
     *
     * @param declarations 按优先级排列的源码声明
     * @param target Spring 注解的全限定名
     * @return 匹配到的使用处及其组合链，没有匹配时返回空值
     * @throws IllegalArgumentException 同一元素重复声明映射时抛出
     */
    private Match find(List<? extends Element> declarations, String target) {
        for (var declaration : declarations) {
            Match result = null;
            for (var annotation : declaration.getAnnotationMirrors()) {
                var chain = new ArrayList<AnnotationMirror>();
                if (follow(annotation, target, chain, new HashSet<>())) {
                    if (result != null && target.equals(MAPPING)) {
                        throw new IllegalArgumentException();
                    }
                    result = new Match(declaration, chain);
                }
            }
            if (result != null) {
                return result;
            }
        }
        return null;
    }

    /**
     * 展开运行时可见的元注解，拒绝工作区中冒用 Spring 全限定名的声明。
     *
     * @param annotation 当前注解镜像
     * @param target 需要匹配的框架类型
     * @param chain 当前搜索路径
     * @param visited 已展开的类型
     * @return 是否已找到目标并保留对应路径
     */
    private boolean follow(
            AnnotationMirror annotation, String target, List<AnnotationMirror> chain,
            Set<Element> visited
    ) {
        var declared = annotation.getAnnotationType();
        var type = (TypeElement) declared.asElement();
        var name = type.getQualifiedName().toString();
        if (declared.getKind() == TypeKind.ERROR || name.startsWith("java.")
                || !visited.add(type)
                || name.startsWith("org.springframework.") && trees.getPath(type) != null) {
            return false;
        }
        chain.add(annotation);
        if (name.equals(target)) {
            return true;
        }
        var retention = type.getAnnotation(java.lang.annotation.Retention.class);
        if (retention != null
                && retention.value() == java.lang.annotation.RetentionPolicy.RUNTIME) {
            for (var parent : type.getAnnotationMirrors()) {
                if (follow(parent, target, chain, visited)) {
                    return true;
                }
            }
        }
        chain.removeLast();
        return false;
    }

    /**
     * 按接口优先的顺序遍历源码中的继承关系，重用编译器的声明身份处理菱形继承。
     *
     * @param type 当前声明
     * @param hierarchy 已访问的源码类型
     * @return 是否存在不可见的父声明
     */
    private boolean collect(TypeElement type, Set<TypeElement> hierarchy) {
        if (!hierarchy.add(type)) {
            return false;
        }
        var parents = new ArrayList<TypeMirror>(type.getInterfaces());
        parents.add(type.getSuperclass());
        boolean incomplete = false;
        for (var parent : parents) {
            if (parent.getKind() == TypeKind.ERROR) {
                incomplete = true;
            } else if (parent instanceof DeclaredType declared
                    && !parent.toString().equals("java.lang.Object")) {
                var element = (TypeElement) declared.asElement();
                incomplete |= trees.getPath(element) == null || collect(element, hierarchy);
            }
        }
        return incomplete;
    }

    /**
     * 未解析的注解可能携带额外映射条件，缺失时不能据此判定路由冲突。
     *
     * @param declaration 源码中的类型或方法
     * @return 语法树中的注解是否缺少有效的编译器镜像
     */
    private boolean unresolved(Element declaration) {
        var tree = trees.getTree(declaration);
        var annotations = switch (tree) {
            case ClassTree type -> type.getModifiers().getAnnotations();
            case MethodTree method -> method.getModifiers().getAnnotations();
            case VariableTree parameter -> parameter.getModifiers().getAnnotations();
            case null, default -> List.of();
        };
        var mirrors = declaration.getAnnotationMirrors();
        return annotations.size() > mirrors.size() || mirrors.stream()
                .anyMatch(mirror -> mirror.getAnnotationType().getKind() == TypeKind.ERROR);
    }

    /**
     * 只分析种子文件中的具体控制器，单个方法的无效条件不影响其他路由。
     *
     * @param seed 宿主指定的控制器文件
     * @param name 控制器全限定名
     */
    private void controller(Source seed, String name) {
        var type = elements.getTypeElement(name);
        if (type == null || trees.getPath(type) == null || !type.getKind().isClass()
                || type.getModifiers().contains(Modifier.ABSTRACT)
                || !trees.getPath(type).getCompilationUnit().getSourceFile().toUri()
                .equals(seed.file().toUri())) {
            omitted++;
            return;
        }
        var hierarchy = new LinkedHashSet<TypeElement>();
        boolean incomplete = collect(type, hierarchy);
        var declarations = List.copyOf(hierarchy);
        if (find(declarations, "org.springframework.stereotype.Controller") == null) {
            omitted++;
            return;
        }
        var prefix = find(declarations, MAPPING);
        var shared = prefix == null ? Map.<String, List<String>>of() : prefix.attributes();
        var typeMapping = prefix == null ? null : annotationLocation(prefix);
        incomplete |= declarations.stream().anyMatch(this::unresolved);
        if (incomplete) {
            omitted++;
        }
        incomplete |=
                find(declarations, "org.springframework.context.annotation.Conditional") != null;
        boolean responseBody = find(declarations, WEB + "ResponseBody") != null;
        var inherited = declarations.stream().skip(1)
                .flatMap(parent -> ElementFilter.methodsIn(parent.getEnclosedElements()).stream())
                .toList();
        for (var method : ElementFilter.methodsIn(elements.getAllMembers(type))) {
            if (trees.getPath(method) == null) {
                continue;
            }
            try {
                var methods = new ArrayList<ExecutableElement>();
                methods.add(method);
                for (var candidate : inherited) {
                    if (candidate.getSimpleName().equals(method.getSimpleName())
                            && elements.overrides(method, candidate, type)) {
                        methods.add(candidate);
                    }
                }
                var mapping = find(methods, MAPPING);
                boolean unknown = methods.stream().anyMatch(this::unresolved);
                if (mapping != null) {
                    endpoints.add(endpoint(
                            seed, type, methods, shared, typeMapping, mapping, responseBody,
                            incomplete || unknown
                    ));
                } else if (unknown) {
                    omitted++;
                }
            } catch (RuntimeException invalidMapping) {
                // 不向宿主发送可能带有源码或敏感常量的异常消息。
                omitted++;
            }
        }
    }

    /**
     * 由发行包中的 Spring MVC 实现解析路径和条件，保留否定表达式。
     *
     * @param attributes 编译器解析的映射属性
     * @return 对应单一声明的框架映射
     * @throws IllegalArgumentException 请求方法或条件值无法解析时抛出
     */
    private static RequestMappingInfo build(Map<String, List<String>> attributes) {
        return RequestMappingInfo.paths(attributes.getOrDefault("path", List.of())
                        .toArray(String[]::new))
                .methods(attributes.getOrDefault("method", List.of()).stream()
                        .map(RequestMethod::valueOf).toArray(RequestMethod[]::new))
                .params(attributes.getOrDefault("params", List.of()).toArray(String[]::new))
                .headers(attributes.getOrDefault("headers", List.of()).toArray(String[]::new))
                .consumes(attributes.getOrDefault("consumes", List.of()).toArray(String[]::new))
                .produces(attributes.getOrDefault("produces", List.of()).toArray(String[]::new))
                .build();
    }

    /**
     * 将框架的条件集合转为顺序稳定的协议字段。
     *
     * @param values 已按框架规则去重的条件
     * @return 每个条件一项的字符串列表
     */
    private static List<String> expressions(Collection<?> values) {
        return values.stream().map(Object::toString).sorted().toList();
    }

    /**
     * 用框架规则合并两层约束。契约声明的完整范围用于从参数反查处理器，
     * 单独记录方法名供反向导航，避免将方法注解的起点当成光标位置。
     *
     * @param seed 控制器文件
     * @param controller 控制器声明
     * @param methods 实际处理方法及被重写的声明
     * @param shared 类级映射属性，未声明时为空集合
     * @param typeMapping 生效的类级注解位置，未声明时为空值
     * @param mapping 方法级映射
     * @param responseBody 类级声明是否写入响应体
     * @param incomplete 是否缺失父类型
     * @return 一条包含全部候选路径的静态映射
     * @throws IllegalArgumentException 路径、条件或方法位置无效时抛出
     */
    private Map<String, Object> endpoint(
            Source seed, TypeElement controller,
            List<ExecutableElement> methods, Map<String, List<String>> shared,
            Map<String, Object> typeMapping, Match mapping, boolean responseBody, boolean incomplete
    ) {
        var method = methods.getFirst();
        var signature = (ExecutableType) types.asMemberOf(
                (DeclaredType) controller.asType(),
                method
        );
        var local = mapping.attributes();
        var relative = local.getOrDefault("path", List.of());
        var base = shared.getOrDefault("path", List.of());
        // Spring 会构造所有路径的笛卡尔积，必须在调用框架前限制内存开销。
        if (relative.size() > 256 || base.size() > 256 || relative.size() * base.size() > 1024
                || Stream.concat(relative.stream(), base.stream())
                .anyMatch(path -> path.length() > 4096)) {
            throw new IllegalArgumentException();
        }
        var info = build(local);
        if (!shared.isEmpty()) {
            info = build(shared).combine(info);
        }
        if (info.isEmptyMapping()) {
            info = info.mutate().paths("", "/").build();
        }
        // 应用提供的版本策略不能在静态分析时运行，保留原声明及基线版本后缀。
        var version = local.getOrDefault("version", List.of("")).getFirst();
        if (version.isBlank()) {
            version = shared.getOrDefault("version", List.of("")).getFirst();
        }
        boolean dynamic = Stream.concat(
                        local.values().stream(),
                        shared.values().stream()
                )
                .flatMap(Collection::stream)
                .anyMatch(text -> text.contains("${") || text.contains("#{"));
        var annotation = mapping.chain.getFirst().getAnnotationType().toString();
        var result = new LinkedHashMap<String, Object>();
        result.put("controller", controller.getQualifiedName().toString());
        result.put("controllerId", seed.id);
        result.put("method", method.getSimpleName().toString());
        result.put("paths", expressions(info.getPatternValues()));
        result.put("methods", expressions(info.getMethodsCondition().getMethods()));
        result.put("params", expressions(info.getParamsCondition().getExpressions()));
        result.put("headers", expressions(info.getHeadersCondition().getExpressions()));
        result.put("consumes", expressions(info.getConsumesCondition().getExpressions()));
        result.put("produces", expressions(info.getProducesCondition().getExpressions()));
        result.put("version", version.isBlank() ? null : version);
        result.put("parameters", parameters(methods, signature));
        result.put("responseBody", responseBody || find(methods, WEB + "ResponseBody") != null);
        result.put("responseType", displayType(signature.getReturnType()));
        result.put(
                "origin", !mapping.owner.getEnclosingElement().equals(controller)
                        ? "Inherited" : annotation.startsWith(WEB) ? "Direct" : "Composed"
        );
        result.put("uncertain", incomplete || dynamic || !version.isBlank());
        result.put("location", location(method, trees.getTree(method), true));
        result.put("mapping", annotationLocation(mapping));
        result.put("typeMapping", typeMapping);
        if (!mapping.owner.equals(method)) {
            var contract = trees.getTree(mapping.owner);
            result.put("contract", location(mapping.owner, contract, true));
            result.put("contractDeclaration", location(mapping.owner, contract, false));
        }
        result.put("declaration", location(method, trees.getTree(method), false));
        return result;
    }

    /**
     * 组合注解可能在多处复用，反查位置应落在当前声明的注解使用处。
     *
     * @param mapping 生效的类级或方法级映射
     * @return 注解及其参数所覆盖的源码范围
     * @throws IllegalArgumentException 编译器未提供完整的注解位置时抛出
     */
    private Map<String, Object> annotationLocation(Match mapping) {
        var annotation = trees.getTree(mapping.owner, mapping.chain.getFirst());
        return location(mapping.owner, annotation, false);
    }

    /**
     * 不回传类型使用处的注解及其属性，避免把无关源码值拼入类型名称。
     *
     * @param type 已代入具体控制器的类型
     * @return 无注解的签名，无法安全展示时返回空值
     */
    private String displayType(TypeMirror type) {
        var text = type.toString();
        if (!text.contains("@")) {
            return text;
        }
        return types.asElement(type) instanceof TypeElement element
                ? element.getQualifiedName().toString() : null;
    }

    /**
     * 按形参序号继承接口注解，优先采用具体方法的名称和实例化类型。
     *
     * @param methods 实际方法及其重写链
     * @param signature 在具体控制器上下文中解析的签名
     * @return 显式标注的路径变量、查询参数和请求体
     */
    private List<Map<String, Object>> parameters(
            List<ExecutableElement> methods,
            ExecutableType signature
    ) {
        var result = new ArrayList<Map<String, Object>>();
        for (int index = 0; index < signature.getParameterTypes().size(); index++) {
            var candidates = new ArrayList<VariableElement>();
            for (var method : methods) {
                candidates.add(method.getParameters().get(index));
            }
            for (var kind : List.of("PathVariable", "RequestParam", "RequestBody")) {
                var match = find(candidates, WEB + kind);
                if (match == null) {
                    continue;
                }
                var attributes = match.attributes();
                var name = attributes.getOrDefault("name", List.of("")).getFirst();
                var type = signature.getParameterTypes().get(index);
                boolean required = !attributes.containsKey("defaultValue")
                        && !types.erasure(type).toString().equals("java.util.Optional")
                        && !attributes.getOrDefault("required", List.of()).contains("false");
                var parameter = new LinkedHashMap<String, Object>();
                parameter.put("kind", kind);
                parameter.put("required", required);
                parameter.put("ty", displayType(type));
                parameter.put(
                        "name",
                        name.isBlank() ? candidates.getFirst().getSimpleName().toString() : name
                );
                parameter.put("location", location(match.owner, trees.getTree(match.owner), false));
                result.add(parameter);
                break;
            }
        }
        return result;
    }

    /**
     * 根据编译器记录的 UTF-16 偏移定位声明，方法跳转只选中方法名。
     *
     * @param owner 所在的源码声明
     * @param tree 声明或注解语法树
     * @param identifier 是否只返回方法标识符范围
     * @return 以文件编号和零基范围表示的位置
     * @throws IllegalArgumentException 编译器未提供完整范围或找不到方法名时抛出
     */
    private Map<String, Object> location(Element owner, Tree tree, boolean identifier) {
        var unit = trees.getPath(owner).getCompilationUnit();
        var source = sources.get(unit.getSourceFile().toUri());
        var positions = trees.getSourcePositions();
        long start = positions.getStartPosition(unit, tree);
        long end = positions.getEndPosition(unit, tree);
        if (start < 0 || end < start || end > source.content.length()) {
            throw new IllegalArgumentException();
        }
        if (identifier && tree instanceof MethodTree method) {
            var name = method.getName().toString();
            int afterType = (int) positions.getEndPosition(unit, method.getReturnType());
            start = skipTrivia(source.content, afterType, (int) end);
            if (!source.content.startsWith(name, (int) start) || start + name.length() > end) {
                throw new IllegalArgumentException();
            }
            end = start + name.length();
        }
        return Map.of(
                "id", source.id, "range", Map.of(
                        "start", position(unit.getLineMap(), start),
                        "end", position(unit.getLineMap(), end)
                )
        );
    }

    /**
     * javac 的公共树接口只提供返回类型末尾的位置，跳过空白和注释后核对已解析的方法名。
     *
     * @param content 当前快照
     * @param start 返回类型末尾
     * @param end 方法声明末尾
     * @return 首个非空白且不在注释内的字符偏移
     * @throws IllegalArgumentException 缺少完整注释或遇到可能改变分词的 Unicode 转义时抛出
     */
    private static int skipTrivia(String content, int start, int end) {
        int cursor = start;
        while (cursor < end) {
            if (Character.isWhitespace(content.charAt(cursor))) {
                cursor++;
            } else if (content.startsWith("/*", cursor)) {
                int close = content.indexOf("*/", cursor + 2);
                if (close < 0 || close >= end) {
                    throw new IllegalArgumentException();
                }
                cursor = close + 2;
            } else if (content.startsWith("//", cursor)) {
                while (cursor < end && content.charAt(cursor) != '\n'
                        && content.charAt(cursor) != '\r') {
                    cursor++;
                }
            } else {
                break;
            }
        }
        if (content.substring(start, cursor).contains("\\u")) {
            throw new IllegalArgumentException();
        }
        return cursor;
    }

    /**
     * 使用行首偏移计算 UTF-16 列，避免 javac 把制表符扩展成多个字符。
     *
     * @param lines 当前文件的换行索引
     * @param offset 以 UTF-16 码元计的绝对偏移
     * @return 编辑器使用的零基坐标
     */
    private static Map<String, Long> position(LineMap lines, long offset) {
        long line = lines.getLineNumber(offset);
        return Map.of("line", line - 1, "character", offset - lines.getStartPosition(line));
    }
}
