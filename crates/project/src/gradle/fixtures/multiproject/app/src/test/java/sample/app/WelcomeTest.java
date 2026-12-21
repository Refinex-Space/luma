package sample.app;

import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;

/**
 * 验证应用模块的展示规则和核心模块的姓名清理能配合使用。
 *
 * @author refinex
 */
final class WelcomeTest {
    /**
     * 验证核心模块先合并空白，再由应用模块处理首字母。
     */
    @Test
    void formatsNormalizedName() {
        assertEquals("Hello, Ada Lovelace!", Welcome.greeting("  ada   Lovelace  "));
    }

    /**
     * 验证缺失姓名与纯空白姓名采用同一称呼。
     */
    @Test
    void usesFallbackRecipient() {
        assertEquals("Hello, there!", Welcome.greeting(null));
        assertEquals("Hello, there!", Welcome.greeting("   "));
    }
}
