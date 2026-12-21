package sample.core;

import org.apache.commons.lang3.StringUtils;

import java.util.function.UnaryOperator;

/**
 * 规范化姓名，再交给调用方选择展示格式。
 *
 * @author refinex
 */
public final class NameRenderer {
    /**
     * 每次调用独立处理姓名，无需创建渲染器实例。
     */
    private NameRenderer() {
    }

    /**
     * 合并姓名中的连续空白，让不同调用方共享同一套清理规则。
     *
     * @param name 原始姓名，允许为 {@code null}
     * @param formatter 接收清理后姓名的格式化函数
     * @return 格式化函数的返回值，未提供姓名时传给函数空字符串
     * @throws NullPointerException 格式化函数为 {@code null} 时抛出
     * @throws RuntimeException 格式化函数执行失败时原样传播
     */
    public static String render(String name, UnaryOperator<String> formatter) {
        String normalized = StringUtils.normalizeSpace(name);
        return formatter.apply(normalized == null ? "" : normalized);
    }
}
