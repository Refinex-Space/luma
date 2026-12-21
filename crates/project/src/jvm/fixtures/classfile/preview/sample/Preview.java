package sample;

/**
 * 使用 Java 25 的基本类型模式触发真实预览版本标志。
 *
 * @author refinex
 */
public final class Preview {
    /**
     * 仅通过编译生成测试文件。
     */
    private Preview() {
    }

    /**
     * 检查整数能否无损转换为有符号字节。
     *
     * @param value 待检查的整数
     * @return 数值能用字节精确表示时返回真
     */
    public static boolean fitsByte(int value) {
        return value instanceof byte;
    }
}
