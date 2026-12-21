package sample;

import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.util.ArrayList;
import java.util.List;

/**
 * 用同一份源文件比较不同目标版本的常量池、内部类与源行映射。
 *
 * @param <T> 保留在签名中、擦除后以数字表示的样本类型
 * @author refinex
 */
@BytecodeDemo.Marker("annotation-only-fixture")
public final class BytecodeDemo<T extends Number> {
    /**
     * 让编译期注解与运行期注解能在同一份输出中区分。
     *
     * @author refinex
     */
    @Retention(RetentionPolicy.CLASS)
    @interface Marker {
        /**
         * 仅检查元素名会被保留。
         *
         * @return 不应出现在分析结果中的注解文本
         */
        String value();
    }

    /**
     * 双槽常量之后的常量池编号仍应与 javap 一致。
     */
    public static final long LIMIT = 9876543210L;

    /**
     * 检查泛型字段签名和运行期注解。
     */
    @Deprecated
    private final List<T> items = new ArrayList<>();

    /**
     * 构造供内部类捕获的空集合。
     */
    public BytecodeDemo() {
    }

    /**
     * 为泛型方法保留其独立于描述符的签名。
     *
     * @param <U> 可以加入当前集合的数字子类型
     * @param value 本次加入的数字
     * @return 加入后的元素总数
     */
    @Marker("method-only-fixture")
    public <U extends T> int append(@Marker("parameter-only-fixture") U value) {
        items.add(value);
        return items.size();
    }

    /**
     * 为稀疏分支、字符串拼接和字符串脱敏提供样本。
     *
     * @param key 分支选择器
     * @return 由分支决定的示例文本
     */
    public String describe(int key) {
        switch (key) {
            case 1:
                return "literal-only-fixture";
            case 100:
                return "count=" + items.size();
            default:
                return key < 0 ? "low" : "high";
        }
    }

    /**
     * 验证嵌套二进制类名与外部源文件之间的对应关系。
     *
     * @author refinex
     */
    public final class Inner {
        /**
         * 创建绑定外部集合的视图。
         */
        public Inner() {
        }

        /**
         * 让编译器按目标版本决定如何访问外部类私有字段。
         *
         * @return 外部集合是否为空
         */
        public boolean empty() {
            return items.isEmpty();
        }
    }
}
