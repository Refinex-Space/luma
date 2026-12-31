package sample;

/**
 * 在泛型基类中重新声明值方法，并为数量重载提供默认实现。
 *
 * @param <T> 子类选择的值类型
 * @author refinex
 */
public abstract class AbstractFormatter<T> implements Formatter<T> {
    /**
     * 允许下一层抽象类复用数量格式。
     */
    protected AbstractFormatter() {
    }

    /**
     * 将具体值的格式化策略留给最下层实现。
     *
     * @param value 待处理的非空值
     * @return 按具体格式转换后的值
     */
    @Override
    public abstract T format(T value);

    /**
     * 将数量转换为十进制字符串。
     *
     * @param count 报表中的记录数
     * @return 不带单位的十进制表示
     */
    @Override
    public String format(int count) {
        return Integer.toString(count);
    }
}
