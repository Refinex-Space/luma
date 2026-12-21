import com.sun.source.util.JavacTask;

import javax.lang.model.SourceVersion;
import javax.lang.model.element.Element;
import javax.lang.model.element.ElementKind;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.type.ArrayType;
import javax.lang.model.type.DeclaredType;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.util.Elements;
import javax.lang.model.util.Types;
import javax.tools.Diagnostic;
import javax.tools.DiagnosticCollector;
import javax.tools.JavaFileObject;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;
import java.io.IOException;
import java.io.Writer;
import java.lang.classfile.*;
import java.lang.classfile.attribute.*;
import java.lang.classfile.constantpool.*;
import java.lang.classfile.instruction.*;
import java.lang.constant.ClassDesc;
import java.lang.constant.MethodTypeDesc;
import java.lang.module.ModuleFinder;
import java.net.URI;
import java.util.*;
import java.util.regex.Pattern;
import java.util.stream.Collectors;

import static java.nio.charset.StandardCharsets.UTF_8;

/**
 * 使用 JDK 的只读类文件模型检查宿主传入的单份字节快照。
 *
 * <p>常量、注解和指令只取结构信息。既不解析引导方法的运行结果，也不加载被检查的类。
 *
 * @author refinex
 */
public final class ClassInspector {
    /**
     * 宿主已经检查文件大小，仍要防止读取期间输入意外增长。
     */
    private static final int MAX_INPUT = 16 * 1024 * 1024;

    /**
     * 在行预算之外预留二进制类名、源文件名和固定的 JSON 外层结构。
     */
    private static final int MAX_ROW_BYTES = 8 * 1024 * 1024 - 64 * 1024;

    /**
     * 单行文本过长时保留前缀，避免重复引用超长描述符放大结果。
     */
    private static final int MAX_TEXT = 4096;

    /**
     * 不向客户端传送控制字符和双向文本控制标记。
     */
    private static final Pattern CONTROLS = Pattern.compile("[\\p{Cc}\\p{Cf}\\p{Cs}]");

    /**
     * 通过系统模块描述符覆盖 XML 等不在 java 命名空间下的 JDK 包，不访问项目模块。
     */
    private static final Set<String> SYSTEM_PACKAGES = ModuleFinder.ofSystem().findAll().stream()
            .flatMap(module -> module.descriptor().packages().stream())
            .collect(Collectors.toUnmodifiableSet());

    /**
     * 按分区保留已编码的行，只有解析全部成功才写入标准输出。
     */
    private final Map<String, StringJoiner> sections = new LinkedHashMap<>();

    /**
     * 以二进制类名聚合引用，同一个重载只核实一次。
     */
    private final Map<String, Set<String>> references = new LinkedHashMap<>();

    /**
     * 剩余的 UTF-8 行预算。首次无法容纳整行即停，避免没有方法头的指令。
     */
    private int remainingBytes = MAX_ROW_BYTES;

    /**
     * 已包含的总行数，所有分区共用上限。
     */
    private int rowCount;

    /**
     * 完全省略或发生文本截断的行数。
     */
    private int omitted;

    /**
     * 为一次请求固定分区顺序。
     */
    private ClassInspector() {
        for (String title : List.of(
                "Class", "Bytecode", "Methods", "Fields", "Annotations",
                "Signatures", "JDK API", "Constant pool"
        )) {
            sections.put(title, new StringJoiner(","));
        }
    }

    /**
     * 读取一份以 EOF 结束的快照。格式错误时只返回失败状态，不透传解析器中的常量或路径。
     *
     * @param arguments 唯一参数为目标 Java 发行版，零表示采用类文件自身的目标
     */
    public static void main(String[] arguments) {
        try {
            int release = Integer.parseInt(arguments[0]);
            byte[] bytes = System.in.readNBytes(MAX_INPUT + 1);
            if (arguments.length != 1 || release < 0 || bytes.length > MAX_INPUT) {
                throw new IllegalArgumentException();
            }
            ClassModel model = ClassFile.of().parse(bytes);
            String json = new ClassInspector().inspect(model, release);
            System.out.write(json.getBytes(UTF_8));
            System.out.flush();
        } catch (IOException | RuntimeException | StackOverflowError | OutOfMemoryError failure) {
            // 恶意循环引用或深层嵌套可能耗尽独立进程的栈或堆。失败后不能发布部分结果。
            System.exit(1);
        }
    }

    /**
     * 先解析类与成员，再通过独立编译器上下文核实收集到的符号。
     *
     * @param model JDK 从输入字节建立的惰性模型
     * @param release 宿主指定的发行版，零表示取类文件版本
     * @return 可交由宿主反序列化的单份报告
     * @throws IllegalArgumentException 版本、类名或引用的类文件结构非法时抛出
     */
    private String inspect(ClassModel model, int release) {
        int major = model.majorVersion();
        int minor = model.minorVersion();
        boolean preview = major >= ClassFile.JAVA_12_VERSION
                && minor == ClassFile.PREVIEW_MINOR_VERSION;
        String name = model.thisClass().asInternalName().replace('/', '.');
        if (major < ClassFile.JAVA_1_VERSION
                || (major >= ClassFile.JAVA_12_VERSION && minor != 0 && !preview)
                || !model.thisClass().asSymbol().isClassOrInterface()
                || name.length() > MAX_TEXT || CONTROLS.matcher(name).find()) {
            throw new IllegalArgumentException();
        }
        String source = model.findAttribute(Attributes.sourceFile())
                .map(attribute -> attribute.sourceFile().stringValue())
                .filter(file -> !file.isBlank() && file.length() <= MAX_TEXT
                        && !file.contains("/") && !file.contains("\\") && !file.contains(":")
                        && !file.equals(".") && !file.equals(".."))
                .filter(file -> !CONTROLS.matcher(file).find())
                .orElse(null);

        row("Class", name, flags(model.flags()), null);
        row("Class", "version", major + "." + minor + (preview ? " (preview)" : ""), null);
        model.superclass()
                .ifPresent(parent -> row("Class", "super", parent.asInternalName(), null));
        for (ClassEntry contract : model.interfaces()) {
            row("Class", "interface", contract.asInternalName(), null);
        }
        attributes(name, model);
        for (FieldModel field : model.fields()) {
            String fieldName = field.fieldName().stringValue();
            String descriptor = field.fieldType().stringValue();
            reference(field.fieldTypeSymbol());
            row("Fields", fieldName, descriptor + " " + flags(field.flags()), null);
            attributes(fieldName + ":" + descriptor, field);
        }
        for (MethodModel method : model.methods()) {
            String methodName = method.methodName().stringValue();
            String descriptor = method.methodType().stringValue();
            reference(method.methodTypeSymbol());
            String detail = descriptor + " " + flags(method.flags());
            String key = methodName + descriptor;
            attributes(key, method);
            CodeAttribute code = method.findAttribute(Attributes.code()).orElse(null);
            if (code != null) {
                attributes(key, code);
            }
            row("Methods", methodName, detail, code == null ? null : firstLine(code));
        }
        for (PoolEntry entry : model.constantPool()) {
            row("Constant pool", "#" + entry.index(), constant(entry), null);
        }
        int compiledFor = major - ClassFile.JAVA_1_VERSION + 1;
        checkApi(release == 0 ? compiledFor : release, compiledFor);
        // 指令数量可能远超其他分区的总和，最后收录以保证仍能浏览声明和依赖。
        for (MethodModel method : model.methods()) {
            method.findAttribute(Attributes.code()).ifPresent(code -> bytecode(method, code));
        }

        StringJoiner output = new StringJoiner(",");
        sections.forEach((title, rows) -> {
            if (rows.length() != 0) {
                output.add("{\"title\":" + quote(title) + ",\"rows\":[" + rows + "]}");
            }
        });
        return "{\"name\":" + quote(name) + ",\"source\":" + (
                source == null ? "null" : quote(source))
                + ",\"major\":" + major + ",\"minor\":" + minor
                + ",\"sections\":[" + output + "],\"omitted\":" + omitted + "}";
    }

    /**
     * 以 JVMS 的标志名显示声明，避免将同位的字段与方法标志混淆。
     *
     * @param flags 来自声明自身的访问标志
     * @return 十六进制掩码与该位置适用的标志名
     */
    private static String flags(AccessFlags flags) {
        return "0x" + Integer.toHexString(flags.flagsMask()) + flags.flags().stream()
                .map(flag -> " ACC_" + flag.name())
                .collect(Collectors.joining());
    }

    /**
     * 从声明、代码和记录组件中取出泛型签名与注解的目标信息。
     *
     * @param owner 包含描述符的成员名，类级别使用二进制类名
     * @param element 带属性表的模型节点
     */
    private void attributes(String owner, AttributedElement element) {
        for (Attribute<?> attribute : element.attributes()) {
            String kind = attribute.attributeName().stringValue();
            switch (attribute) {
                case SignatureAttribute signature -> {
                    signatureReferences(element, signature);
                    row("Signatures", owner, signature.signature().stringValue(), null);
                }
                case RuntimeVisibleAnnotationsAttribute visible ->
                        annotations(owner, kind, visible.annotations());
                case RuntimeInvisibleAnnotationsAttribute invisible ->
                        annotations(owner, kind, invisible.annotations());
                case RuntimeVisibleParameterAnnotationsAttribute visible ->
                        parameters(owner, kind, visible.parameterAnnotations());
                case RuntimeInvisibleParameterAnnotationsAttribute invisible ->
                        parameters(owner, kind, invisible.parameterAnnotations());
                case RuntimeVisibleTypeAnnotationsAttribute visible ->
                        typeAnnotations(owner, kind, visible.annotations());
                case RuntimeInvisibleTypeAnnotationsAttribute invisible ->
                        typeAnnotations(owner, kind, invisible.annotations());
                case RecordAttribute record -> {
                    for (RecordComponentInfo component : record.components()) {
                        reference(component.descriptorSymbol());
                        attributes("record " + component.name().stringValue(), component);
                    }
                }
                default -> {
                    // 不读取源码调试扩展或未知的自定义负载。
                }
            }
        }
    }

    /**
     * 使用属性中的实际槽位标识参数，编译器可能省略合成参数的注解槽。
     *
     * @param owner 包含方法描述符的声明
     * @param kind 区分保留策略的属性名
     * @param parameters 按属性下标排列的参数注解
     */
    private void parameters(String owner, String kind, List<List<Annotation>> parameters) {
        for (int index = 0; index < parameters.size(); index++) {
            annotations(owner, kind + "[" + index + "]", parameters.get(index));
        }
    }

    /**
     * 保留类型注解的目标类别，避免将返回类型上的注解视为整个方法的注解。
     *
     * @param owner 所在声明
     * @param kind 区分保留策略的属性名
     * @param annotations 当前属性中的类型注解
     */
    private void typeAnnotations(String owner, String kind, List<TypeAnnotation> annotations) {
        for (TypeAnnotation annotation : annotations) {
            String target = kind + " " + annotation.targetInfo().targetType();
            annotations(owner, target, List.of(annotation.annotation()));
        }
    }

    /**
     * 注解值可能含有敏感配置，保留类型和元素数量即可辨认声明。
     *
     * @param owner 所在声明
     * @param kind 属性名和适用的目标信息
     * @param annotations 需要逐个展示的注解
     */
    private void annotations(String owner, String kind, List<Annotation> annotations) {
        for (Annotation annotation : annotations) {
            reference(annotation.classSymbol());
            String type = annotation.className().stringValue();
            row(
                    "Annotations",
                    owner,
                    kind + " " + type + " (" + annotation.elements().size() + ")",
                    null
            );
        }
    }

    /**
     * 方法导航只认第一条指令的真实源行。不同表指向同一位置时采用与 JDK 遍历相同的后者。
     *
     * @param code 当前方法的代码属性
     * @return 首条指令有映射时返回其一基源行，否则返回空
     */
    private static Integer firstLine(CodeAttribute code) {
        Integer first = null;
        for (var table : code.findAttributes(Attributes.lineNumberTable())) {
            for (var entry : table.lineNumbers()) {
                if (entry.startPc() == 0) {
                    first = entry.lineNumber() > 0 ? entry.lineNumber() : null;
                }
            }
        }
        return first;
    }

    /**
     * 按指令实际字节数累计偏移，伪指令只更新源行状态，方法之间不继承行号。
     *
     * @param method 声明信息，用于在首条指令前分隔不同重载
     * @param code 当前方法的代码属性
     * @throws IllegalArgumentException 方法长度和解析到的指令不一致时抛出
     */
    private void bytecode(MethodModel method, CodeAttribute code) {
        if (code.codeLength() <= 0 || code.codeLength() > 65535) {
            throw new IllegalArgumentException();
        }
        int offset = 0;
        Integer line = null;
        for (CodeElement element : code) {
            if (element instanceof LineNumber number) {
                line = number.line() > 0 ? number.line() : null;
            } else if (element instanceof Instruction instruction) {
                if (offset == 0) {
                    String detail = method.methodType().stringValue() + " " + flags(method.flags());
                    row("Bytecode", method.methodName().stringValue(), detail, line);
                }
                if (full()) {
                    omitted++;
                    offset += instruction.sizeInBytes();
                    continue;
                }
                String label = Integer.toString(offset);
                if (label.length() < 4) {
                    label = "0".repeat(4 - label.length()) + label;
                }
                String opcode = instruction.opcode().name().toLowerCase(Locale.ROOT);
                String operands = operands(code, instruction);
                row("Bytecode", label, operands.isEmpty() ? opcode : opcode + " " + operands, line);
                offset += instruction.sizeInBytes();
            }
        }
        if (offset != code.codeLength()) {
            throw new IllegalArgumentException();
        }
    }

    /**
     * 仅在指令有显式操作数时输出，跳转位置和常量池编号均采用原文件中的坐标。
     *
     * @param code 负责将标签转换为字节偏移的当前方法
     * @param instruction 已由 JDK 解码的指令
     * @return 操作数文本，无显式操作数时为空串
     */
    private static String operands(CodeAttribute code, Instruction instruction) {
        return switch (instruction) {
            case BranchInstruction jump -> Integer.toString(code.labelToBci(jump.target()));
            case DiscontinuedInstruction.JsrInstruction jump ->
                    Integer.toString(code.labelToBci(jump.target()));
            case DiscontinuedInstruction.RetInstruction ret -> Integer.toString(ret.slot());
            case ConstantInstruction.ArgumentConstantInstruction literal ->
                    literal.constantValue().toString();
            case ConstantInstruction.LoadConstantInstruction load ->
                    "#" + load.constantEntry().index();
            case FieldInstruction access -> member(access.field(), 0);
            case InvokeInstruction call -> member(call.method(), call.count());
            case InvokeDynamicInstruction call ->
                    "#" + call.invokedynamic().index() + ", 0 " + call.name().stringValue()
                            + ":" + call.type().stringValue();
            case LoadInstruction load when load.sizeInBytes() > 1 -> Integer.toString(load.slot());
            case StoreInstruction store when store.sizeInBytes() > 1 ->
                    Integer.toString(store.slot());
            case IncrementInstruction increment -> increment.slot() + ", " + increment.constant();
            case NewObjectInstruction allocation -> typeOperand(allocation.className());
            case NewPrimitiveArrayInstruction array ->
                    array.typeKind().name().toLowerCase(Locale.ROOT);
            case NewReferenceArrayInstruction array -> typeOperand(array.componentType());
            case NewMultiArrayInstruction array ->
                    "#" + array.arrayType().index() + ", " + array.dimensions()
                            + " " + array.arrayType().asInternalName();
            case TypeCheckInstruction check -> typeOperand(check.type());
            case TableSwitchInstruction table ->
                    branches(code, table.defaultTarget(), tableCases(table));
            case LookupSwitchInstruction lookup ->
                    branches(code, lookup.defaultTarget(), lookup.cases());
            default -> "";
        };
    }

    /**
     * 为类型操作数保留符号名和可交叉查询的常量池编号。
     *
     * @param type 指令中的类或数组引用
     * @return 原始索引与内部名
     */
    private static String typeOperand(ClassEntry type) {
        return "#" + type.index() + " " + type.asInternalName();
    }

    /**
     * 在指令旁保留重载描述符，避免为查看被调方法而反复查表。
     *
     * @param entry 指令中的字段或方法引用
     * @param count 接口调用消耗的操作数栈槽位数，其他指令取零
     * @return 索引、内部类名、成员名和描述符
     */
    private static String member(MemberRefEntry entry, int count) {
        String index = "#" + entry.index() + (count == 0 ? "" : ", " + count);
        return index + " " + entry.owner().asInternalName() + "."
                + entry.name().stringValue() + ":" + entry.type().stringValue();
    }

    /**
     * JDK 的密集跳转表会省略跳向默认分支的槽位，按原始上下界还原以便与 javap 对照。
     *
     * @param table 由方法代码解析出的密集跳转表
     * @return 依键值排列、包含默认槽的全部分支
     */
    private static List<SwitchCase> tableCases(TableSwitchInstruction table) {
        Map<Integer, Label> targets = table.cases().stream()
                .collect(Collectors.toMap(SwitchCase::caseValue, SwitchCase::target));
        List<SwitchCase> cases = new ArrayList<>();
        // 使用更宽的循环变量，避免最后一个键等于 Integer.MAX_VALUE 时回绕。
        for (long key = table.lowValue(); key <= table.highValue(); key++) {
            Label destination = targets.getOrDefault((int) key, table.defaultTarget());
            cases.add(SwitchCase.of((int) key, destination));
        }
        return cases;
    }

    /**
     * 稀疏和密集分支表共用同一个目标坐标系，长表优先保留默认分支。
     *
     * @param code 当前指令所在的方法
     * @param fallback 未命中时跳转的标签
     * @param cases 跳转指令中的显式分支和还原的密集表槽位
     * @return 分支键和方法内字节偏移
     */
    private static String branches(CodeAttribute code, Label fallback, List<SwitchCase> cases) {
        StringBuilder targets = new StringBuilder("default -> ").append(code.labelToBci(fallback));
        for (SwitchCase branch : cases) {
            targets.append(", ").append(branch.caseValue()).append(" -> ")
                    .append(code.labelToBci(branch.target()));
        }
        return targets.toString();
    }

    /**
     * 显示常量池关系，所有文本字面量及可能作为注解值的数字都只保留种类与槽位。
     *
     * @param entry 已跳过长整数和双精度常量占位槽的有效条目
     * @return 可与 javap 的常量池逐项比对的结构
     */
    private String constant(PoolEntry entry) {
        return switch (entry) {
            case ClassEntry type -> {
                reference(type.asSymbol());
                yield "Class #" + type.name().index() + " " + type.asInternalName();
            }
            case MemberRefEntry ref -> {
                String kind = switch (ref) {
                    case FieldRefEntry field -> "Fieldref";
                    case InterfaceMethodRefEntry method -> "InterfaceMethodref";
                    case MethodRefEntry method -> "Methodref";
                };
                String key = ref.name().stringValue() + ":" + ref.type().stringValue();
                String owner = ref.owner().asInternalName().replace('/', '.');
                if (platform(owner)) {
                    references.computeIfAbsent(owner, ignored -> new LinkedHashSet<>()).add(key);
                }
                yield kind + " #" + ref.owner().index() + ".#" + ref.nameAndType().index()
                        + " " + ref.owner().asInternalName() + "." + key;
            }
            case NameAndTypeEntry pair -> {
                String type = pair.type().stringValue();
                if (type.startsWith("(")) {
                    reference(MethodTypeDesc.ofDescriptor(type));
                } else {
                    reference(ClassDesc.ofDescriptor(type));
                }
                yield "NameAndType #" + pair.name().index() + ":#" + pair.type().index()
                        + " " + pair.name().stringValue() + ":" + type;
            }
            case MethodHandleEntry handle ->
                    "MethodHandle " + handle.kind() + ":#" + handle.reference().index();
            case MethodTypeEntry method -> {
                reference(method.asSymbol());
                yield "MethodType #" + method.descriptor().index() + " "
                        + method.descriptor().stringValue();
            }
            case DynamicConstantPoolEntry dynamic -> {
                String kind = dynamic instanceof InvokeDynamicEntry ? "InvokeDynamic" : "Dynamic";
                yield kind + " #" + dynamic.bootstrapMethodIndex() + ":#"
                        + dynamic.nameAndType().index() + " bootstrap #"
                        + dynamic.bootstrap().bootstrapMethod().index();
            }
            case ModuleEntry module ->
                    "Module #" + module.name().index() + " " + module.name().stringValue();
            case PackageEntry location ->
                    "Package #" + location.name().index() + " " + location.name().stringValue();
            case StringEntry text -> "String #" + text.utf8().index();
            case Utf8Entry text -> "Utf8 (" + text.length() + ")";
            case IntegerEntry number -> "Integer";
            case FloatEntry number -> "Float";
            case LongEntry number -> "Long";
            case DoubleEntry number -> "Double";
        };
    }

    /**
     * 限定符号查询范围，命名空间本身不能证明某个类型由 JDK 提供。
     *
     * @param binaryName 带包名的二进制类名
     * @return 是否应在隔离的标准符号表中核实
     */
    private static boolean platform(String binaryName) {
        int separator = binaryName.lastIndexOf('.');
        return separator > 0 && (binaryName.startsWith("java.") || binaryName.startsWith("javax.")
                || binaryName.startsWith("jdk.")
                || SYSTEM_PACKAGES.contains(binaryName.substring(0, separator)))
                && SourceVersion.isName(binaryName);
    }

    /**
     * 根据属性的声明位置选择 JDK 的签名解析器，补齐擦除后仅留在泛型签名中的依赖。
     *
     * @param element 携带签名的类、方法、字段或记录组件
     * @param attribute 当前声明的原始泛型签名
     * @throws IllegalArgumentException 签名与所属的声明种类不符时抛出
     */
    private void signatureReferences(AttributedElement element, SignatureAttribute attribute) {
        List<Signature.TypeParam> parameters;
        if (element instanceof ClassModel) {
            ClassSignature signature = attribute.asClassSignature();
            reference(signature.superclassSignature());
            signature.superinterfaceSignatures().forEach(this::reference);
            parameters = signature.typeParameters();
        } else if (element instanceof MethodModel) {
            MethodSignature signature = attribute.asMethodSignature();
            signature.arguments().forEach(this::reference);
            signature.throwableSignatures().forEach(this::reference);
            reference(signature.result());
            parameters = signature.typeParameters();
        } else {
            reference(attribute.asTypeSignature());
            return;
        }
        for (Signature.TypeParam parameter : parameters) {
            parameter.classBound().ifPresent(this::reference);
            parameter.interfaceBounds().forEach(this::reference);
        }
    }

    /**
     * 遍历数组、嵌套声明和有界通配符。类型变量与无界通配符本身不形成额外类引用。
     *
     * @param signature JDK 解码的单个类型签名
     */
    private void reference(Signature signature) {
        if (signature instanceof Signature.ClassTypeSig type) {
            reference(type.classDesc());
            type.outerType().ifPresent(this::reference);
            for (var argument : type.typeArgs()) {
                if (argument instanceof Signature.TypeArg.Bounded bounded) {
                    reference(bounded.boundType());
                }
            }
        } else if (signature instanceof Signature.ArrayTypeSig array) {
            reference(array.componentSignature());
        }
    }

    /**
     * 方法参数和返回类型即使未生成类常量，也属于声明中的类型依赖。
     *
     * @param method 已按 JVMS 验证的描述符
     */
    private void reference(MethodTypeDesc method) {
        reference(method.returnType());
        method.parameterList().forEach(this::reference);
    }

    /**
     * 去除数组层级后按二进制名去重，不对符号执行解析或类加载。
     *
     * @param type 字段、方法、注解或常量池中的类型
     */
    private void reference(ClassDesc type) {
        while (type.isArray()) {
            type = type.componentType();
        }
        if (type.isClassOrInterface()) {
            String descriptor = type.descriptorString();
            String name = descriptor.substring(1, descriptor.length() - 1).replace('/', '.');
            if (platform(name)) {
                references.computeIfAbsent(name, ignored -> new LinkedHashSet<>());
            }
        }
    }

    /**
     * 达到任一上限后不再分配操作数字符串，仍继续核对指令长度并计数。
     *
     * @return 宿主请求的报告预算是否已用尽
     */
    private boolean full() {
        return rowCount >= 100000 || remainingBytes == 0;
    }

    /**
     * 在 UTF-8 预算内收录一行。整行被舍弃和仅文本被缩短时都让宿主知道结果不完整。
     *
     * @param section 固定的宿主分区名
     * @param label 用于交叉定位的索引或成员名
     * @param value 当前行的结构信息
     * @param line 可核实的一基行号，缺少映射时为空
     */
    private void row(String section, String label, String value, Integer line) {
        if (full()) {
            omitted++;
            return;
        }
        boolean shortened = label.length() + value.length() > MAX_TEXT;
        if (shortened) {
            if (label.length() > MAX_TEXT / 2) {
                label = label.substring(0, MAX_TEXT / 2 - 1) + "…";
            }
            if (value.length() > MAX_TEXT - label.length()) {
                value = value.substring(0, MAX_TEXT - label.length() - 1) + "…";
            }
        }
        String json = "{\"label\":" + quote(label) + ",\"value\":" + quote(value)
                + ",\"line\":" + line + "}";
        int length = json.getBytes(UTF_8).length + 1;
        if (length > remainingBytes) {
            remainingBytes = 0;
            omitted++;
            return;
        }
        sections.get(section).add(json);
        remainingBytes -= length;
        rowCount++;
        if (shortened) {
            omitted++;
        }
    }

    /**
     * 为 JSON 输出转义剩余的引号和反斜杠，显示文本中的不可见控制符统一换成占位符。
     *
     * @param text 来自类文件或固定标题的字符串
     * @return 带双引号的 JSON 字符串
     */
    private static String quote(String text) {
        String clean = CONTROLS.matcher(text).replaceAll("�");
        return "\"" + clean.replace("\\", "\\\\").replace("\"", "\\\"") + "\"";
    }

    /**
     * 只有其他发行版提供同一个符号时，才报告目标符号表中缺少该 API。
     *
     * <p>无证据时保留问号，例如第三方的 javax 包、签名多态调用和本机不支持的发行版。
     *
     * @param target 需要验证的发行版
     * @param compiledFor 类文件主版本对应的发行版，可用于查找现已移除的 API
     */
    private void checkApi(int target, int compiledFor) {
        if (references.isEmpty()) {
            return;
        }
        Set<String> requested = new LinkedHashSet<>();
        references.forEach((owner, members) -> {
            requested.add(owner);
            for (String member : members) {
                requested.add(owner + "." + member);
            }
        });
        Optional<Set<String>> available = symbols(target);
        Set<String> known = new HashSet<>(available.orElse(Set.of()));
        if (available.isPresent()) {
            int current = Runtime.version().feature();
            if (compiledFor != target && !known.containsAll(requested)) {
                symbols(compiledFor).ifPresent(known::addAll);
            }
            if (current != target && current != compiledFor && !known.containsAll(requested)) {
                symbols(current).ifPresent(known::addAll);
            }
        }
        String label = "--release " + target;
        for (String key : requested) {
            String status = available.orElse(Set.of()).contains(key) ? " ✓"
                    : known.contains(key) ? " ✗" : " ?";
            row("JDK API", label + status, key, null);
        }
    }

    /**
     * 让 javac 从系统映像或 ct.sym 提供发行版符号。编译单元固定在内存，不传入项目源码。
     *
     * @param release 请求的 Java 发行版
     * @return 目标符号表能证明存在的引用，无法建立可信的编译上下文时为空
     */
    private Optional<Set<String>> symbols(int release) {
        var compiler = ToolProvider.getSystemJavaCompiler();
        if (compiler == null || release < 8 || release > Runtime.version().feature()) {
            return Optional.empty();
        }
        var diagnostics = new DiagnosticCollector<JavaFileObject>();
        try (var manager = compiler.getStandardFileManager(diagnostics, Locale.ROOT, UTF_8)) {
            manager.setLocationFromPaths(StandardLocation.CLASS_PATH, List.of());
            manager.setLocationFromPaths(StandardLocation.SOURCE_PATH, List.of());
            manager.setLocationFromPaths(StandardLocation.MODULE_PATH, List.of());
            manager.setLocationFromPaths(StandardLocation.ANNOTATION_PROCESSOR_PATH, List.of());
            var probe = SimpleJavaFileObject.forSource(
                    URI.create("mem:///Probe.java"),
                    "class Probe {}"
            );
            var options = List.of(
                    "--release",
                    Integer.toString(release),
                    "-proc:none",
                    "-implicit:none"
            );
            var task = (JavacTask) compiler.getTask(
                    Writer.nullWriter(), manager, diagnostics, options, null, List.of(probe)
            );
            task.parse();
            task.analyze();
            Elements elements = task.getElements();
            Types types = task.getTypes();
            Set<String> matches = new HashSet<>();
            for (var entry : references.entrySet()) {
                String owner = entry.getKey();
                TypeElement type = elements.getTypeElement(owner.replace('$', '.'));
                if (type == null || !elements.getBinaryName(type).contentEquals(owner)
                        || !type.getModifiers().contains(Modifier.PUBLIC)) {
                    continue;
                }
                matches.add(owner);
                if (entry.getValue().isEmpty()) {
                    continue;
                }
                for (Element element : elements.getAllMembers(type)) {
                    Set<Modifier> modifiers = element.getModifiers();
                    if (!modifiers.contains(Modifier.PUBLIC)
                            && !modifiers.contains(Modifier.PROTECTED)) {
                        continue;
                    }
                    String key = memberKey(element, elements, types);
                    if (key != null && entry.getValue().contains(key)) {
                        matches.add(owner + "." + key);
                    }
                }
            }
            if (diagnostics.getDiagnostics()
                    .stream()
                    .anyMatch(d -> d.getKind() == Diagnostic.Kind.ERROR)) {
                return Optional.empty();
            }
            return Optional.of(matches);
        } catch (IOException | RuntimeException failure) {
            // 缺少 ct.sym 或某个模块不可解析，仍可显示已成功读取的字节码。
            return Optional.empty();
        }
    }

    /**
     * 将编译器中的字段和方法转换为常量池的查找键，避免只按名称误认重载。
     *
     * @param element 当前类型的声明或继承成员
     * @param elements 同一发行版的元素工具
     * @param types 同一发行版的类型工具
     * @return 成员名和擦除后的描述符，嵌套类型等无关声明返回空
     */
    private static String memberKey(Element element, Elements elements, Types types) {
        if (element instanceof VariableElement field && field.getKind().isField()) {
            return field.getSimpleName() + ":" + descriptor(
                    types.erasure(field.asType()),
                    elements
            );
        }
        if (element instanceof ExecutableElement method
                && (method.getKind() == ElementKind.METHOD
                || method.getKind() == ElementKind.CONSTRUCTOR)) {
            StringBuilder key = new StringBuilder(method.getSimpleName()).append(":(");
            for (VariableElement parameter : method.getParameters()) {
                key.append(descriptor(types.erasure(parameter.asType()), elements));
            }
            return key.append(')')
                    .append(descriptor(types.erasure(method.getReturnType()), elements))
                    .toString();
        }
        return null;
    }

    /**
     * 将已擦除的编译器类型转换为 JVMS 描述符，内部类使用二进制名而非源代码中的限定名。
     *
     * @param type 已消除类型参数的字段、参数或返回类型
     * @param elements 当前发行版的符号工具
     * @return 用于精确匹配重载的单个类型描述符
     * @throws IllegalArgumentException 符号表含有不能编码的错误类型时抛出
     */
    private static String descriptor(TypeMirror type, Elements elements) {
        return switch (type.getKind()) {
            case BOOLEAN -> "Z";
            case BYTE -> "B";
            case CHAR -> "C";
            case SHORT -> "S";
            case INT -> "I";
            case LONG -> "J";
            case FLOAT -> "F";
            case DOUBLE -> "D";
            case VOID -> "V";
            case ARRAY -> "[" + descriptor(((ArrayType) type).getComponentType(), elements);
            case DECLARED -> {
                var declaration = (TypeElement) ((DeclaredType) type).asElement();
                yield "L" + elements.getBinaryName(declaration).toString().replace('.', '/') + ";";
            }
            default -> throw new IllegalArgumentException();
        };
    }
}
