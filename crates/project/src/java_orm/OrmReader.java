import com.sun.source.tree.ClassTree;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.LineMap;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TreePath;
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
import javax.lang.model.type.ExecutableType;
import javax.lang.model.type.TypeKind;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.util.ElementFilter;
import javax.lang.model.util.Elements;
import javax.lang.model.util.Types;
import javax.tools.Diagnostic;
import javax.tools.DiagnosticListener;
import javax.tools.JavaFileObject;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;
import java.beans.Introspector;
import java.io.BufferedInputStream;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.Writer;
import java.net.URI;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.jar.Attributes;
import java.util.jar.JarFile;

import static java.nio.charset.StandardCharsets.UTF_8;

/**
 * 读取单个 Java 模块的内存快照，输出持久层声明及其源码位置。
 * 只让编译器读取依赖符号，禁止加载项目代码、生成字节码或发现处理器。
 *
 * @author refinex
 */
public final class OrmReader {
    /**
     * 按真实声明所在包区分 Spring Data 接口和同名的业务接口。
     */
    private static final String SPRING = "org.springframework.data.";

    /**
     * MyBatis 的 Mapper、语句和参数注解共用此包。
     */
    private static final String MYBATIS = "org.apache.ibatis.annotations.";

    /**
     * 只将实体间的关联作为关系边，不将基本值集合当作实体。
     */
    private static final List<String> RELATIONS = List.of(
            "OneToOne", "OneToMany", "ManyToOne", "ManyToMany"
    );

    /**
     * 只读取静态语句，Provider 需要运行应用代码才能构造 SQL。
     */
    private static final List<String> STATEMENTS = List.of("Select", "Insert", "Update", "Delete");

    /**
     * 为 JSON 外层对象和省略计数预留空间，避免截断单个类型。
     */
    private static final int OUTPUT_LIMIT = 8 * 1024 * 1024 - 128;

    /**
     * 达到上限后编译器不再报告后续文件中的类型错误，整批只能作为候选。
     */
    private static final int ERROR_LIMIT = 256;

    /**
     * 编译器持有的语法树，负责定位实际声明。
     */
    private final Trees trees;

    /**
     * 编译器按接口覆盖关系筛选继承的方法。
     */
    private final Elements elements;

    /**
     * 在具体子类型中代入泛型参数。
     */
    private final Types types;

    /**
     * 只有出现在本次请求中的内存文件才可以作为跳转目标。
     */
    private final Map<URI, Source> sources;

    /**
     * 收集无法完成归属分析的文件，不保留可能含源码的诊断文本。
     */
    private final Set<URI> errors;

    /**
     * 当前类型及其来源存在缺口，宿主不得把推断结果当作确定映射。
     */
    private boolean uncertain;

    /**
     * 无法定位、重复或超出结果预算的声明数量。
     */
    private int omitted;

    /**
     * 固定当前模块的符号表和由宿主提供的文件身份。
     *
     * @param task 已完成分析的编译任务
     * @param sources 文件 URI 对应的内存快照
     * @param errors 发生编译错误的快照 URI
     */
    private OrmReader(JavacTask task, Map<URI, Source> sources, Set<URI> errors) {
        trees = Trees.instance(task);
        elements = task.getElements();
        types = task.getTypes();
        this.sources = sources;
        this.errors = errors;
    }

    /**
     * 以内存 URI 隔离同名文件，文件名永不参与本地文件系统查找。
     *
     * @param id 宿主分配的文件号
     * @param content 解码后的源码快照
     * @author refinex
     */
    private record Source(int id, String content) {
        /**
         * 构造 javac 可读的源码对象，只保留合法的 Java 文件名。
         *
         * @param name 不含目录的文件名
         * @return 只读内存文件
         * @throws IllegalArgumentException 文件名不对应 Java 类型时抛出
         */
        JavaFileObject file(String name) {
            if (!name.endsWith(".java")
                    || !SourceVersion.isIdentifier(name.substring(0, name.length() - 5))) {
                throw new IllegalArgumentException();
            }
            var uri = URI.create("mem:///" + id + "/" + name);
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
     * 接受一批长度前缀编码的快照，只在标准输出返回一份 JSON。
     *
     * @param args 启动器保留参数
     */
    public static void main(String[] args) {
        byte[] reply;
        try (var input = new DataInputStream(new BufferedInputStream(System.in))) {
            reply = read(input);
        } catch (IOException | RuntimeException | StackOverflowError failure) {
            // 异常消息可能含源码、依赖路径或查询语句，交由宿主统一报告分析失败。
            System.exit(1);
            return;
        }
        System.out.writeBytes(reply);
    }

    /**
     * 在分配内存前检查宿主给出的非负数量或字节长度。
     *
     * @param input 大端输入流
     * @param maximum 单项上限
     * @return 已校验的非负整数
     * @throws IOException 输入不完整或超出约定范围时抛出
     */
    private static int count(DataInputStream input, int maximum) throws IOException {
        int value = input.readInt();
        if (value < 0 || value > maximum) {
            throw new IOException();
        }
        return value;
    }

    /**
     * 严格解码标准 UTF-8，禁止替换坏字符后继续使用偏移。
     *
     * @param input 大端输入流
     * @param maximum 本项允许的字节数
     * @return 解码结果
     * @throws IOException 文本损坏、截断或超过预算时抛出
     */
    private static String string(DataInputStream input, int maximum) throws IOException {
        byte[] bytes = new byte[count(input, maximum)];
        input.readFully(bytes);
        return UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString();
    }

    /**
     * 限制编译器只能读取宿主投影的依赖，阻止清单引入额外的查找路径。
     *
     * @param path 临时目录中的类文件根或归档
     * @return 已核实的依赖路径
     * @throws IOException 路径无效、归档损坏或清单另含类路径时抛出
     */
    private static Path library(Path path) throws IOException {
        if (Files.isSymbolicLink(path) || !path.isAbsolute()) {
            throw new IOException();
        }
        if (!Files.isDirectory(path)) {
            if (!Files.isRegularFile(path) || !path.toString().endsWith(".jar")) {
                throw new IOException();
            }
            try (var jar = new JarFile(path.toFile(), false)) {
                var manifest = jar.getManifest();
                if (manifest != null && manifest.getMainAttributes().containsKey(
                        Attributes.Name.CLASS_PATH
                )) {
                    throw new IOException();
                }
            }
        }
        return path;
    }

    /**
     * 单次编译整组内存文件，使导入、重载和泛型解析共用同一符号表。
     *
     * @param input 文件快照和依赖位置
     * @return UTF-8 编码的结果对象
     * @throws IOException 输入或依赖不可读取、快照编号重复时抛出
     */
    private static byte[] read(DataInputStream input) throws IOException {
        var sources = new LinkedHashMap<URI, Source>();
        var files = new ArrayList<JavaFileObject>();
        var ids = new HashSet<Integer>();
        int remaining = 32 * 1024 * 1024;
        for (int index = count(input, 4096); index > 0; index--) {
            int id = count(input, Integer.MAX_VALUE);
            if (!ids.add(id)) {
                throw new IOException();
            }
            String name = string(input, 1024);
            String content = string(input, Math.min(remaining, 2 * 1024 * 1024));
            remaining -= content.getBytes(UTF_8).length;
            var source = new Source(id, content);
            var file = source.file(name);
            sources.put(file.toUri(), source);
            files.add(file);
        }
        var libraries = new ArrayList<Path>();
        for (int index = count(input, 2048); index > 0; index--) {
            libraries.add(library(Path.of(string(input, 16 * 1024))));
        }
        if (files.isEmpty()) {
            return "{\"types\":[],\"omitted\":0}".getBytes(UTF_8);
        }
        var errors = new HashSet<URI>();
        var errorCount = new AtomicInteger();
        var compiler = ToolProvider.getSystemJavaCompiler();
        DiagnosticListener<JavaFileObject> listener = diagnostic -> {
            if (diagnostic.getKind() == Diagnostic.Kind.ERROR) {
                if (errorCount.incrementAndGet() == ERROR_LIMIT || diagnostic.getSource() == null) {
                    errors.addAll(sources.keySet());
                } else {
                    errors.add(diagnostic.getSource().toUri());
                }
            }
        };
        try (var manager = compiler.getStandardFileManager(listener, Locale.ROOT, UTF_8)) {
            manager.setLocationFromPaths(StandardLocation.CLASS_PATH, libraries);
            manager.setLocationFromPaths(StandardLocation.SOURCE_PATH, List.of());
            // javac 即使关闭注解处理也会在处理器路径查找可自动启动的插件。
            manager.setLocationFromPaths(StandardLocation.ANNOTATION_PROCESSOR_PATH, List.of());
            var task = (JavacTask) compiler.getTask(
                    Writer.nullWriter(), manager, listener,
                    List.of(
                            "-proc:none",
                            "-implicit:none",
                            "-Xmaxerrs",
                            Integer.toString(ERROR_LIMIT)
                    ),
                    null, files
            );
            var units = task.parse();
            task.analyze();
            return new OrmReader(task, sources, errors).result(units);
        }
    }

    /**
     * 按源码声明收集顶层和成员类型。遇到重复限定名时保留歧义，避免采用 javac
     * 错误恢复期间碰巧选中的第一份声明。
     *
     * @param parent 编译单元或所在类型
     * @param members 当前层的声明
     * @param prefix 包名及外部类型限定前缀
     * @param declared 每个限定名唯一的可导航声明，冲突时值为空
     */
    private void collect(
            TreePath parent, List<? extends Tree> members, String prefix,
            Map<String, TreePath> declared
    ) {
        for (var member : members) {
            if (!(member instanceof ClassTree declaration)
                    || declaration.getKind() == Tree.Kind.ANNOTATION_TYPE
                    || declaration.getSimpleName().isEmpty()) {
                continue;
            }
            var path = new TreePath(parent, declaration);
            String name = prefix + declaration.getSimpleName();
            if (declared.containsKey(name)) {
                omitted++;
                declared.put(name, null);
            } else {
                declared.put(name, path);
            }
            collect(path, declaration.getMembers(), name + ".", declared);
        }
    }

    /**
     * 在完整的类型之间截断输出，单个损坏声明不影响其他文件。
     *
     * @param units 本次请求的编译单元
     * @return 唯一的 JSON 响应
     */
    private byte[] result(Iterable<? extends CompilationUnitTree> units) {
        var declared = new LinkedHashMap<String, TreePath>();
        for (var unit : units) {
            String prefix = unit.getPackageName() == null ? "" : unit.getPackageName() + ".";
            collect(new TreePath(unit), unit.getTypeDecls(), prefix, declared);
        }
        var reply = new StringBuilder("{\"types\":[");
        int remaining = OUTPUT_LIMIT;
        for (var entry : declared.entrySet()) {
            try {
                var path = entry.getValue();
                if (remaining <= 0 || path == null
                        || !(trees.getElement(path) instanceof TypeElement type)
                        || !type.getQualifiedName().contentEquals(entry.getKey())) {
                    omitted++;
                    continue;
                }
                uncertain = false;
                var row = new StringBuilder();
                json(row, describe(type));
                int bytes = row.toString().getBytes(UTF_8).length + 1;
                if (bytes > remaining) {
                    remaining = 0;
                    omitted++;
                    continue;
                }
                if (remaining != OUTPUT_LIMIT) {
                    reply.append(',');
                }
                reply.append(row);
                remaining -= bytes;
            } catch (RuntimeException invalidDeclaration) {
                omitted++;
            }
        }
        return reply.append("],\"omitted\":")
                .append(omitted)
                .append('}')
                .toString()
                .getBytes(UTF_8);
    }

    /**
     * 只编码本读取器产生的字符串、整数、布尔值、空值、列表和固定键对象。
     *
     * @param output 当前类型的 JSON 缓冲区
     * @param value 内部协议字段
     * @throws IllegalArgumentException 当前声明过大或字段包含不支持的类型时抛出
     */
    private static void json(StringBuilder output, Object value) {
        if (output.length() > OUTPUT_LIMIT) {
            throw new IllegalArgumentException();
        }
        if (value instanceof String text) {
            if (text.length() > 65536) {
                throw new IllegalArgumentException();
            }
            output.append('"');
            for (int index = 0; index < text.length(); index++) {
                char character = text.charAt(index);
                if (character == '"' || character == '\\') {
                    output.append('\\').append(character);
                } else if (character < 32 || Character.isSurrogate(character)) {
                    output.append("\\u").append(Integer.toHexString(0x10000 | character), 1, 5);
                } else {
                    output.append(character);
                }
            }
            output.append('"');
        } else if (value instanceof Map<?, ?> object) {
            output.append('{');
            boolean first = true;
            for (var entry : object.entrySet()) {
                if (!first) {
                    output.append(',');
                }
                json(output, entry.getKey());
                output.append(':');
                json(output, entry.getValue());
                first = false;
            }
            output.append('}');
        } else if (value instanceof List<?> list) {
            output.append('[');
            for (int index = 0; index < list.size(); index++) {
                if (index > 0) {
                    output.append(',');
                }
                json(output, list.get(index));
            }
            output.append(']');
        } else if (value == null || value instanceof Number || value instanceof Boolean) {
            output.append(value);
        } else {
            throw new IllegalArgumentException();
        }
    }

    /**
     * 跳过声明关键字和标识符之间的注释、空白，遇到可能改变分词的转义时放弃定位。
     *
     * @param text 快照内容
     * @param cursor 搜索起点
     * @param end 声明结束偏移
     * @return 第一个非空白且不在注释内的字符位置
     * @throws IllegalArgumentException 注释不完整或包含 Unicode 转义时抛出
     */
    private static int skipTrivia(String text, int cursor, int end) {
        int start = cursor;
        while (cursor < end) {
            if (Character.isWhitespace(text.charAt(cursor))) {
                cursor++;
            } else if (text.startsWith("/*", cursor)) {
                int close = text.indexOf("*/", cursor + 2);
                if (close < 0 || close >= end) {
                    throw new IllegalArgumentException();
                }
                cursor = close + 2;
            } else if (text.startsWith("//", cursor)) {
                while (cursor < end && text.charAt(cursor) != '\n' && text.charAt(cursor) != '\r') {
                    cursor++;
                }
            } else {
                break;
            }
        }
        if (text.substring(start, cursor).contains("\\u")) {
            throw new IllegalArgumentException();
        }
        return cursor;
    }

    /**
     * 使用行首偏移计算 UTF-16 列，避免 javac 把制表符展开为多列。
     *
     * @param lines 当前文件的行索引
     * @param offset 源码中的 UTF-16 位置
     * @return 零基 LSP 坐标
     */
    private static Map<String, Long> position(LineMap lines, int offset) {
        long line = lines.getLineNumber(offset);
        return Map.of("line", line - 1, "character", offset - lines.getStartPosition(line));
    }

    /**
     * 使用树节点的声明边界核实名称，绝不在注解值或注释中搜索同名字符串。
     *
     * @param row 要补充来源和范围的结果
     * @param element 编译器已归属的类型、字段或方法
     * @param owner 当前输出类型所在文件号，类型自身传入空值
     * @return 声明实际所在的文件号
     * @throws IllegalArgumentException 声明不在已提供的快照内或公开树接口不能定位名称时抛出
     */
    private int locate(Map<String, Object> row, Element element, Integer owner) {
        var path = trees.getPath(element);
        var unit = path.getCompilationUnit();
        var uri = unit.getSourceFile().toUri();
        var source = sources.get(uri);
        var positions = trees.getSourcePositions();
        var tree = path.getLeaf();
        int start = (int) positions.getStartPosition(unit, tree);
        int end = (int) positions.getEndPosition(unit, tree);
        if (source == null || start < 0 || end <= start || end > source.content.length()) {
            throw new IllegalArgumentException();
        }
        int cursor;
        if (tree instanceof ClassTree declaration) {
            int modifiers = (int) positions.getEndPosition(unit, declaration.getModifiers());
            cursor = skipTrivia(source.content, Math.max(start, modifiers), end);
            String keyword = tree.getKind().name().toLowerCase(Locale.ROOT);
            if (!source.content.startsWith(keyword, cursor)) {
                throw new IllegalArgumentException();
            }
            cursor += keyword.length();
        } else if (tree instanceof MethodTree method) {
            cursor = (int) positions.getEndPosition(unit, method.getReturnType());
        } else if (tree instanceof VariableTree field) {
            cursor = (int) positions.getEndPosition(unit, field.getType());
            // 同一声明中的多个变量共享类型节点，后续变量从前一个逗号后开始。
            if (path.getParentPath().getLeaf() instanceof ClassTree declaration) {
                for (var sibling : declaration.getMembers()) {
                    if (sibling == field) {
                        break;
                    }
                    if (sibling instanceof VariableTree
                            && positions.getStartPosition(unit, sibling) == start) {
                        cursor = (int) positions.getEndPosition(unit, sibling);
                    }
                }
            }
        } else {
            throw new IllegalArgumentException();
        }
        if (cursor < start || cursor >= end) {
            throw new IllegalArgumentException();
        }
        int offset = skipTrivia(source.content, cursor, end);
        String name = element.getSimpleName().toString();
        if (offset + name.length() > end || !source.content.startsWith(name, offset)) {
            throw new IllegalArgumentException();
        }
        uncertain |= errors.contains(uri);
        if (owner == null) {
            row.put("id", source.id);
        } else {
            row.put("source", owner == source.id ? null : source.id);
        }
        row.put(
                "range", Map.of(
                        "start", position(unit.getLineMap(), offset),
                        "end", position(unit.getLineMap(), offset + name.length())
                )
        );
        return source.id;
    }

    /**
     * 只认编译器实际解析到的限定声明，错误类型的显示名不能证明符号身份。
     *
     * @param type 编译器类型，可为空
     * @return 去除泛型参数的声明限定名，未解析时为空
     */
    private static String qualified(TypeMirror type) {
        if (type != null && type.getKind() == TypeKind.DECLARED
                && ((DeclaredType) type).asElement() instanceof TypeElement declaration) {
            return declaration.getQualifiedName().toString();
        }
        return null;
    }

    /**
     * 用限定名称查找直接标注，跳过编译器恢复出的错误注解类型。
     *
     * @param element 待检查的声明
     * @param names 可接受的完整注解类型名
     * @return 命中的镜像，没有匹配时为空
     */
    private static AnnotationMirror annotation(Element element, String... names) {
        for (var mirror : element.getAnnotationMirrors()) {
            String actual = qualified(mirror.getAnnotationType());
            for (var expected : names) {
                if (expected.equals(actual)) {
                    return mirror;
                }
            }
        }
        return null;
    }

    /**
     * 同时支持迁移前后的两套 JPA API，避免接受其他包的同名注解。
     *
     * @param element 待检查的声明
     * @param name JPA 规范中的注解名
     * @return 符合 JPA 包身份的注解，未标注时为空
     */
    private static AnnotationMirror jpa(Element element, String name) {
        return annotation(element, "jakarta.persistence." + name, "javax.persistence." + name);
    }

    /**
     * 读取编译器归约后的注解实参，无需执行常量所在类的初始化代码。
     *
     * @param mirror 已核实类型的注解，可为空
     * @param key 注解成员名
     * @return 显式指定的常量、枚举符号或类型，未提供时为空
     */
    private static Object value(AnnotationMirror mirror, String key) {
        if (mirror != null) {
            for (var entry : mirror.getElementValues().entrySet()) {
                if (entry.getKey().getSimpleName().contentEquals(key)) {
                    return entry.getValue().getValue();
                }
            }
        }
        return null;
    }

    /**
     * 空名称沿用框架默认值，javac 的错误恢复标记不作为真实常量发布。
     *
     * @param mirror 已核实类型的注解，可为空
     * @param key 注解成员名
     * @param fallback 缺少有效文本时的默认值，可为空
     * @return 有效名称或默认值
     */
    private static String text(AnnotationMirror mirror, String key, String fallback) {
        return value(mirror, key) instanceof String name && !name.isBlank()
                && !name.equals("<error>") ? name : fallback;
    }

    /**
     * 读取访问方式和主键生成策略时仅接受真正的枚举常量。
     *
     * @param mirror 已核实类型的注解，可为空
     * @param key 注解成员名
     * @param fallback 枚举成员未显式指定时的默认值
     * @return 枚举常量名称或默认值
     */
    private static String strategy(AnnotationMirror mirror, String key, String fallback) {
        return value(mirror, key) instanceof VariableElement constant
                && constant.getKind() == ElementKind.ENUM_CONSTANT
                ? constant.getSimpleName().toString() : fallback;
    }

    /**
     * 按代入实参后的父类型遍历继承图，菱形继承只访问同一符号一次。
     *
     * @param root 当前具体类型
     * @return 从子类型到父类型排列的已解析声明
     */
    private List<DeclaredType> hierarchy(TypeMirror root) {
        var pending = new ArrayDeque<TypeMirror>();
        var visited = new HashSet<Element>();
        var hierarchy = new ArrayList<DeclaredType>();
        pending.add(root);
        while (!pending.isEmpty() && visited.size() < 256) {
            var next = pending.removeFirst();
            if (next.getKind() == TypeKind.ERROR) {
                uncertain = true;
            } else if (next.getKind() == TypeKind.DECLARED) {
                var declared = (DeclaredType) next;
                if (visited.add(declared.asElement())
                        && !"java.lang.Object".equals(qualified(next))) {
                    hierarchy.add(declared);
                    pending.addAll(types.directSupertypes(next));
                }
            }
        }
        uncertain |= !pending.isEmpty();
        return hierarchy;
    }

    /**
     * 复用 Spring Data 以 Repository 的首个类型实参确定领域类型的规则。
     * 独立定义的仓库允许从接口层次继承 RepositoryDefinition。
     *
     * @param type 当前接口
     * @param hierarchy 已代入当前接口泛型参数的父类型图
     * @return 确定的领域限定名，非仓库或未绑定泛型时为空
     */
    private String repository(TypeElement type, List<DeclaredType> hierarchy) {
        if (annotation(type, SPRING + "repository.NoRepositoryBean") != null) {
            return null;
        }
        String definition = null;
        for (var parent : hierarchy) {
            String name = qualified(parent);
            if ((SPRING + "repository.Repository").equals(name)
                    || (SPRING + "repository.CrudRepository").equals(name)
                    || (SPRING + "jpa.repository.JpaRepository").equals(name)) {
                var arguments = parent.getTypeArguments();
                String domain = arguments.isEmpty() ? null : qualified(arguments.getFirst());
                uncertain |= domain == null;
                return domain;
            }
            var metadata = annotation(
                    parent.asElement(),
                    SPRING + "repository.RepositoryDefinition"
            );
            if (metadata != null && definition == null) {
                if (value(metadata, "domainClass") instanceof TypeMirror domain) {
                    definition = qualified(domain);
                }
                uncertain |= definition == null;
            }
        }
        return definition;
    }

    /**
     * 为无实体注解的 POJO 和普通接口保留可供 XML 映射核实的成员。
     *
     * @param type 编译器确认的源码类型
     * @return 包含持久层角色、来源和成员的结果
     */
    private Map<String, Object> describe(TypeElement type) {
        var row = new LinkedHashMap<String, Object>();
        int id = locate(row, type, null);
        row.put("name", type.getQualifiedName().toString());
        row.put("kind", type.getKind().name().toLowerCase(Locale.ROOT));
        var entity = jpa(type, "Entity");
        var table = jpa(type, "Table");
        String name = entity == null ? null : text(entity, "name", type.getSimpleName().toString());
        row.put("entity", name);
        row.put("table", text(table, "name", name));
        row.put("explicitTable", text(table, "name", null) != null);
        row.put("schema", text(table, "schema", null));
        row.put("catalog", text(table, "catalog", null));
        var hierarchy = hierarchy(type.asType());
        boolean contract = type.getKind() == ElementKind.INTERFACE;
        String domain = contract ? repository(type, hierarchy) : null;
        row.put("repository", domain);
        row.put("mapper", contract && annotation(type, MYBATIS + "Mapper") != null);
        row.put("properties", contract ? List.of() : properties(type, hierarchy, id));
        row.put("methods", contract ? methods(type, domain != null, id) : List.of());
        row.put("uncertain", uncertain);
        return row;
    }

    /**
     * 普通 Java 父类可以为 XML 提供属性，不能自动成为 JPA 的映射父类。
     *
     * @param type 当前声明
     * @return 是否参与 JPA 属性映射
     */
    private static boolean managed(Element type) {
        return jpa(type, "Entity") != null || jpa(type, "MappedSuperclass") != null
                || jpa(type, "Embeddable") != null;
    }

    /**
     * 复合标识和普通主键均能决定隐式访问方式。
     *
     * @param member 字段或属性读取方法
     * @return 是否为标识属性
     */
    private static boolean identifier(Element member) {
        return jpa(member, "Id") != null || jpa(member, "EmbeddedId") != null;
    }

    /**
     * 根类显式访问方式优先，否则按标识属性的声明位置推断。
     *
     * @param owners 从派生类到基类的参与映射的声明
     * @return 层级内的默认访问方式
     */
    private String defaultAccess(List<TypeElement> owners) {
        String root = strategy(jpa(owners.getLast(), "Access"), "value", null);
        if (root != null) {
            return root;
        }
        for (var owner : owners) {
            for (var member : owner.getEnclosedElements()) {
                if (identifier(member)) {
                    return member.getKind() == ElementKind.FIELD ? "FIELD" : "PROPERTY";
                }
            }
        }
        uncertain |= jpa(owners.getFirst(), "Entity") != null;
        return "FIELD";
    }

    /**
     * 按 JavaBeans 约定保留 URL 一类的首字母大写属性，排除静态和瞬态成员。
     *
     * @param member 编译器声明的成员
     * @return 逻辑属性名，不符合条件时为空
     */
    private static String propertyName(Element member) {
        var modifiers = member.getModifiers();
        if (modifiers.contains(Modifier.STATIC) || modifiers.contains(Modifier.TRANSIENT)
                || jpa(member, "Transient") != null) {
            return null;
        }
        String name = member.getSimpleName().toString();
        if (member.getKind() == ElementKind.FIELD) {
            return name;
        }
        if (member instanceof ExecutableElement method && method.getParameters().isEmpty()
                && method.getReturnType().getKind() != TypeKind.VOID) {
            if (name.startsWith("get") && name.length() > 3) {
                return Introspector.decapitalize(name.substring(3));
            }
            if (name.startsWith("is") && name.length() > 2
                    && method.getReturnType().getKind() == TypeKind.BOOLEAN) {
                return Introspector.decapitalize(name.substring(2));
            }
        }
        return null;
    }

    /**
     * 同一逻辑属性只发布一处来源，成员级访问方式优先于类级默认方式。
     *
     * @param type 具体实体或 XML 候选类
     * @param hierarchy 当前类型的父类型图
     * @param id 所在文件号
     * @return 代入当前类型参数后的可导航属性
     */
    private List<Map<String, Object>> properties(
            TypeElement type, List<DeclaredType> hierarchy, int id
    ) {
        boolean persistent = managed(type);
        var owners = new ArrayList<TypeElement>();
        for (var parent : hierarchy) {
            var owner = (TypeElement) parent.asElement();
            if (owner.getKind().isInterface() || (persistent && !managed(owner))) {
                continue;
            }
            if (trees.getPath(owner) != null) {
                owners.add(owner);
            } else if (persistent) {
                uncertain = true;
            }
        }
        String fallback = persistent ? defaultAccess(owners) : null;
        var selected = new LinkedHashMap<String, Element>();
        for (var owner : owners) {
            var local = new LinkedHashMap<String, Element>();
            String access = strategy(jpa(owner, "Access"), "value", fallback);
            for (var member : owner.getEnclosedElements()) {
                String name = propertyName(member);
                if (name == null) {
                    continue;
                }
                String kind = member.getKind() == ElementKind.FIELD ? "FIELD" : "PROPERTY";
                String explicit = strategy(jpa(member, "Access"), "value", null);
                if (kind.equals(explicit)) {
                    local.put(name, member);
                } else if (explicit != null) {
                    uncertain = true;
                } else if (access == null || kind.equals(access)) {
                    local.putIfAbsent(name, member);
                }
            }
            local.forEach(selected::putIfAbsent);
        }
        var properties = new ArrayList<Map<String, Object>>();
        for (var entry : selected.entrySet()) {
            try {
                properties.add(property(type, entry.getKey(), entry.getValue(), id));
            } catch (RuntimeException invalidProperty) {
                omitted++;
                uncertain = true;
            }
        }
        return properties;
    }

    /**
     * 关联目标优先采用显式类字面量，集合使用元素类型，映射使用值类型。
     *
     * @param mirror 关系注解
     * @param relation 关系种类
     * @param memberType 代入泛型后的字段类型或读取方法返回类型
     * @return 具体目标的限定名，原始集合、错误类型或未绑定泛型返回空值
     */
    private String target(AnnotationMirror mirror, String relation, TypeMirror memberType) {
        var explicit = value(mirror, "targetEntity");
        if (explicit != null) {
            return explicit instanceof TypeMirror type ? qualified(type) : null;
        }
        if (!relation.endsWith("Many")) {
            return qualified(memberType);
        }
        for (var parent : hierarchy(memberType)) {
            var arguments = parent.getTypeArguments();
            if ("java.util.Map".equals(qualified(parent)) && arguments.size() == 2) {
                return qualified(arguments.getLast());
            }
            if ("java.util.Collection".equals(qualified(parent)) && arguments.size() == 1) {
                return qualified(arguments.getFirst());
            }
        }
        return null;
    }

    /**
     * 标记列名的显式来源，让宿主能够区分物理列声明与逻辑属性默认值。
     *
     * @param type 正在输出的具体类型
     * @param name 逻辑属性名
     * @param member 选中的字段或 getter
     * @param id 具体类型的文件号
     * @return 带有标识、生成策略和关联信息的属性
     */
    private Map<String, Object> property(TypeElement type, String name, Element member, int id) {
        var row = new LinkedHashMap<String, Object>();
        locate(row, member, id);
        var memberType = types.asMemberOf((DeclaredType) type.asType(), member);
        if (memberType instanceof ExecutableType getter) {
            memberType = getter.getReturnType();
        }
        uncertain |= memberType.getKind() == TypeKind.ERROR;
        row.put("name", name);
        row.put("ty", memberType.toString());
        row.put("access", member.getKind() == ElementKind.FIELD ? "FIELD" : "PROPERTY");
        var column = jpa(member, "Column");
        row.put("column", text(column, "name", name));
        row.put("explicitColumn", text(column, "name", null) != null);
        row.put("id", identifier(member));
        var generation = jpa(member, "GeneratedValue");
        row.put("generated", generation == null ? null : strategy(generation, "strategy", "AUTO"));
        row.put("joinColumn", text(jpa(member, "JoinColumn"), "name", null));
        String relation = null;
        String target = null;
        String mappedBy = null;
        for (var kind : RELATIONS) {
            var mirror = jpa(member, kind);
            if (mirror != null) {
                relation = kind;
                target = target(mirror, kind, memberType);
                mappedBy = text(mirror, "mappedBy", null);
                uncertain |= target == null;
                break;
            }
        }
        row.put("relation", relation);
        row.put("target", target);
        row.put("mappedBy", mappedBy);
        return row;
    }

    /**
     * 只把可导航的抽象接口方法交给宿主匹配，继承和覆盖由编译器裁决。
     *
     * @param type 具体接口
     * @param repository 是否已识别为 Spring Data 仓库
     * @param id 当前接口的文件号
     * @return 保留重载及跨文件来源的方法列表
     */
    private List<Map<String, Object>> methods(TypeElement type, boolean repository, int id) {
        var rows = new ArrayList<Map<String, Object>>();
        for (var method : ElementFilter.methodsIn(elements.getAllMembers(type))) {
            if (!method.getModifiers().contains(Modifier.ABSTRACT)
                    || trees.getPath(method) == null) {
                continue;
            }
            try {
                var row = new LinkedHashMap<String, Object>();
                locate(row, method, id);
                var signature = (ExecutableType) types.asMemberOf(
                        (DeclaredType) type.asType(),
                        method
                );
                row.put("name", method.getSimpleName().toString());
                row.put("ty", signature.getReturnType().toString());
                var names = new ArrayList<String>();
                var parameterTypes = new ArrayList<String>();
                for (int index = 0; index < method.getParameters().size(); index++) {
                    var parameter = method.getParameters().get(index);
                    var parameterType = signature.getParameterTypes().get(index);
                    if (specialParameter(parameterType, repository)) {
                        continue;
                    }
                    String expected = repository ?
                            SPRING + "repository.query.Param" : MYBATIS + "Param";
                    var alias = annotation(parameter, expected);
                    names.add(text(alias, "value", parameter.getSimpleName().toString()));
                    parameterTypes.add(parameterType.toString());
                }
                row.put("params", names);
                row.put("paramTypes", parameterTypes);
                var query = annotation(method, SPRING + "jpa.repository.Query");
                var nativeQuery = annotation(method, SPRING + "jpa.repository.NativeQuery");
                row.put("query", text(nativeQuery != null ? nativeQuery : query, "value", null));
                row.put(
                        "nativeQuery",
                        nativeQuery != null || Boolean.TRUE.equals(value(query, "nativeQuery"))
                );
                statement(row, method);
                rows.add(row);
            } catch (RuntimeException invalidMethod) {
                omitted++;
                uncertain = true;
            }
        }
        return rows;
    }

    /**
     * 分页、排序及结果回调由框架消费，不计入查询绑定参数。
     *
     * @param parameter 代入泛型后的参数类型
     * @param repository 是否使用 Spring Data 的特殊参数规则
     * @return 当前框架是否自行处理该参数
     */
    private boolean specialParameter(TypeMirror parameter, boolean repository) {
        for (var parent : hierarchy(parameter)) {
            String name = qualified(parent);
            if (repository) {
                if ((SPRING + "domain.Pageable").equals(name) || (SPRING + "domain.Sort").equals(
                        name)
                        || (SPRING + "domain.Limit").equals(name)
                        || (SPRING + "domain.ScrollPosition").equals(name)) {
                    return true;
                }
            } else if ("org.apache.ibatis.session.RowBounds".equals(name)
                    || "org.apache.ibatis.session.ResultHandler".equals(name)) {
                return true;
            }
        }
        return false;
    }

    /**
     * 按 MyBatis 的规则以空格连接字符串数组，不执行脚本或选择运行时数据库分支。
     *
     * @param row 当前候选方法的输出
     * @param method 编译器解析的声明
     */
    private void statement(Map<String, Object> row, ExecutableElement method) {
        String statement = null;
        String sql = null;
        for (var kind : STATEMENTS) {
            var mirror = annotation(method, MYBATIS + kind);
            if (annotation(method, MYBATIS + kind + ".List", MYBATIS + kind + "Provider") != null
                    || (mirror != null && (statement != null
                    || text(mirror, "databaseId", null) != null))) {
                uncertain = true;
                statement = null;
                sql = null;
                break;
            }
            if (value(mirror, "value") instanceof List<?> parts) {
                var fragments = new ArrayList<String>();
                for (var part : parts) {
                    if (part instanceof AnnotationValue constant
                            && constant.getValue() instanceof String fragment
                            && !fragment.equals("<error>")) {
                        fragments.add(fragment);
                    }
                }
                if (fragments.size() != parts.size() || fragments.isEmpty()) {
                    uncertain = true;
                } else {
                    statement = kind.toLowerCase(Locale.ROOT);
                    sql = String.join(" ", fragments).trim();
                }
            }
        }
        row.put("statement", statement);
        row.put("sql", sql);
    }
}
