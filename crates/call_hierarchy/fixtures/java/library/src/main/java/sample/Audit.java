package sample;

/**
 * 声明与字符串格式化签名相同的独立契约，验证多父方法与函数式表达式的定位。
 *
 * @author refinex
 */
@FunctionalInterface
public interface Audit {
    /**
     * 生成供审阅的显示文本。
     *
     * @param value 不含敏感信息的原文
     * @return 审阅者可读的文本
     */
    String format(String value);
}
