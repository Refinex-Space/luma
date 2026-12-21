import java.io.IOException;
import java.lang.classfile.ClassFile;
import java.lang.classfile.CodeBuilder;
import java.lang.classfile.Signature;
import java.lang.classfile.attribute.SignatureAttribute;
import java.lang.classfile.attribute.SourceFileAttribute;
import java.lang.classfile.instruction.SwitchCase;
import java.lang.constant.ClassDesc;
import java.lang.constant.MethodTypeDesc;
import java.util.List;

import static java.lang.constant.ConstantDescs.CD_int;
import static java.lang.constant.ConstantDescs.CD_void;

/**
 * 在内存中构造可重复的超长报告样本，避免在仓库保留大型二进制文件。
 *
 * @author refinex
 */
public final class StressClass {
    /**
     * 仅生成测试输入，不实例化生成的类。
     */
    private StressClass() {
    }

    /**
     * 利用重复指令和共享常量分别触发输出行数与字节数上限。
     *
     * @param arguments 首项取 rows 时生成十万行以上，取 bytes 时产生超长引用
     * @throws IOException 写入标准输出失败时抛出
     */
    public static void main(String[] arguments) throws IOException {
        boolean manyRows = arguments[0].equals("rows");
        ClassDesc owner = ClassDesc.of("sample.Stress");
        String field = manyRows ? "number" : "数".repeat(4500);
        byte[] output = ClassFile.of().build(
                owner, builder -> {
                    builder.with(SourceFileAttribute.of("../Stress.java"));
                    builder.withField(field, CD_int, ClassFile.ACC_STATIC);
                    builder.withField("external", ClassDesc.of("javax.example.External"), 0);
                    // 此处的类型参数擦除后不在字段描述符或类常量中出现。
                    Signature signature = Signature.parseFrom(
                            "Ljava/util/Map<Ljava/net/http/HttpClient;+[Lorg/w3c/dom/Node;>;"
                    );
                    builder.withField(
                            "metadata",
                            ClassDesc.of("java.util.Map"),
                            info -> info.with(SignatureAttribute.of(signature))
                    );
                    for (int method = 0; method < 2; method++) {
                        builder.withMethodBody(
                                "exercise" + method,
                                MethodTypeDesc.of(CD_void),
                                ClassFile.ACC_STATIC,
                                code -> {
                                    operands(code);
                                    if (manyRows) {
                                        for (int index = 0; index < 60000; index++) {
                                            code.nop();
                                        }
                                    } else {
                                        for (int index = 0; index < 1000; index++) {
                                            code.getstatic(owner, field, CD_int).pop();
                                        }
                                    }
                                    code.return_();
                                }
                        );
                    }
                }
        );
        System.out.write(output);
        System.out.flush();
    }

    /**
     * 在预算耗尽前插入有默认槽的密集跳转表、宽指令和多维数组。
     *
     * @param code 由当前生成方法持有的指令构建器
     */
    private static void operands(CodeBuilder code) {
        var selected = code.newLabel();
        var fallback = code.newLabel();
        code.iconst_0().tableswitch(1, 3, fallback, List.of(SwitchCase.of(2, selected)));
        code.labelBinding(selected).nop().labelBinding(fallback);
        code.iconst_0().istore(300).iinc(300, 500);
        code.iconst_1().iconst_1().multianewarray(CD_int.arrayType(2), 2).pop();
    }
}
