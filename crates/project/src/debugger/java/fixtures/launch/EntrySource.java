package sample.launch;

/**
 * 验证源文件名与包可见主类名不一致时，运行配置仍能在目标模块中定位入口。
 *
 * @author refinex
 */
final class AlternateMain {
    /**
     * 仅供虚拟机直接调用静态入口，无需创建实例。
     */
    private AlternateMain() {
    }

    /**
     * 输出入口的实际加载目录，便于区分多个模块中的同名类。
     *
     * @param arguments 由运行配置传入的参数，探针不依赖其内容
     */
    public static void main(String[] arguments) {
        System.out.println("origin=" + AlternateMain.class.getProtectionDomain()
                .getCodeSource()
                .getLocation());
    }
}
