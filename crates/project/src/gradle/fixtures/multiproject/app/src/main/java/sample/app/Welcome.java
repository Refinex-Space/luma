package sample.app;

import org.apache.commons.lang3.StringUtils;
import sample.core.NameRenderer;

/**
 * 根据命令行参数生成问候语，姓名清理由核心模块负责。
 *
 * @author refinex
 */
public final class Welcome {
    /**
     * 命令行入口只使用参数，不保存会话状态。
     */
    private Welcome() {
    }

    /**
     * 输出一行问候语，未指定姓名时使用示例姓名。
     *
     * @param arguments 依次组成姓名的命令行参数，允许为空或 {@code null}
     */
    public static void main(String[] arguments) {
        String name = arguments == null || arguments.length == 0
                ? "luma"
                : String.join(" ", arguments);
        System.out.println(greeting(name));
    }

    /**
     * 将清理后姓名的首字母转为大写，空姓名使用通用问候语。
     *
     * @param name 原始姓名，允许为 {@code null}
     * @return 带有问候对象的英文问候语
     */
    public static String greeting(String name) {
        return NameRenderer.render(name, Welcome::formatGreeting);
    }

    /**
     * 供核心模块在完成姓名清理后回调。
     *
     * @param name 已合并空白的姓名，缺失时为空字符串
     * @return 包含姓名或通用称呼的问候语
     */
    private static String formatGreeting(String name) {
        String recipient = name.isEmpty() ? "there" : StringUtils.capitalize(name);
        return "Hello, " + recipient + "!";
    }
}
