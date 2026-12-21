package sample;

import javax.lang.model.SourceVersion;
import java.net.http.HttpClient;
import java.util.List;

/**
 * 比较 Java 8 与 Java 17 对类型、重载、字段和新增方法的可见性。
 *
 * @author refinex
 */
public final class ModernApi {
    /**
     * 仅提供静态样本。
     */
    private ModernApi() {
    }

    /**
     * 组合旧版成员和不同版本新增的成员。
     *
     * @param text 待检查的字符串
     * @return 用于分辨各调用点的示例结果
     */
    public static boolean blank(String text) {
        return text.isBlank() || text.isEmpty() || List.of(text).contains(text);
    }

    /**
     * 只在公开描述符中引用新版类型，不创建客户端。
     *
     * @param client 任意占位值
     * @return 原值
     */
    public static HttpClient identity(HttpClient client) {
        return client;
    }

    /**
     * 通过已有类型的静态成员确认目标发行版是否提供该字段。
     *
     * @return Java 17 发行版枚举值
     */
    public static SourceVersion version() {
        return SourceVersion.RELEASE_17;
    }

    /**
     * 检查同名方法已有但描述符不同的情况。
     *
     * @param text 待解析的十进制文本
     * @return 解析后的数值
     * @throws NumberFormatException 文本不能表示十进制整数时抛出
     */
    public static int parse(String text) {
        return Integer.parseInt(text, 0, text.length(), 10);
    }
}
