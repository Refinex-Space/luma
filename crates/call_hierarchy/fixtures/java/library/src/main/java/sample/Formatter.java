package sample;

/**
 * 在库模块中声明泛型契约和同名重载，验证解析器能保留实参替换后的签名。
 *
 * @param <T> 格式化前后的值类型
 * @author refinex
 */
public interface Formatter<T> {
    /**
     * 由具体实现按业务规则处理值。
     *
     * @param value 待处理的非空值
     * @return 与输入类型相同的处理结果
     */
    T format(T value);

    /**
     * 使用单独的重载表达数量，与泛型方法的继承关系相互独立。
     *
     * @param count 报表中的记录数
     * @return 数量对应的文本
     */
    String format(int count);
}
