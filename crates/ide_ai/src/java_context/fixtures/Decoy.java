package sample;

/**
 * 验证语义查询可以区分不相关的同名成员、普通文本和真正的跨模块调用。
 * 该类仅供离线分析，测试不执行任何方法。
 *
 * @author refinex
 */
public final class Decoy {
    /**
     * 私有构造器防止测试框架把静态输入实例化为应用组件。
     */
    private Decoy() {
    }

    /**
     * 模拟与业务服务同名、无类型关联的独立方法。
     *
     * @return 包含调用和框架声明字样的纯文本
     */
    public static String message() {
        return "myService.message() @Bean primaryRoute implements ItemApi demo.client.banner";
    }

    /**
     * 提供一个没有被引用的私有方法，用于核对编译器的未使用提示。
     *
     * @return 同名方法的本地调用结果
     */
    private static String unusedHelper() {
        return message();
    }
}
