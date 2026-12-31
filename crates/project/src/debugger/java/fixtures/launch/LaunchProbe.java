package sample.launch;

import java.io.IOException;
import java.net.URL;
import java.util.Arrays;

/**
 * 让两个模块共享同一入口，按类的实际加载位置和进程环境核对运行目标。
 *
 * @author refinex
 */
public final class LaunchProbe {
    /**
     * 启动器通过静态入口调用探针，不需要创建实例。
     */
    private LaunchProbe() {
    }

    /**
     * 输出测试进程的启动信息，交互用例额外等待读取一个输入字节。
     *
     * @param arguments 隔离用例传入的参数，第一个参数为 {@code --wait} 时等待输入
     * @throws IOException 等待交互输入时无法读取标准输入
     */
    public static void main(String[] arguments) throws IOException {
        URL origin = LaunchProbe.class.getProtectionDomain().getCodeSource().getLocation();
        System.out.println("origin=" + origin);
        System.out.println("jdk=" + System.getProperty("java.specification.version"));
        System.out.println("cwd=" + System.getProperty("user.dir"));
        System.out.println("mode=" + System.getProperty("fixture.mode"));
        System.out.println("target=" + System.getenv("LUMA_JAVA_FIXTURE_TARGET"));
        System.out.println("arguments=" + arguments.length + " " + Arrays.toString(arguments));
        if (arguments.length > 0 && "--wait".equals(arguments[0])) {
            System.out.println("input=" + System.in.read());
        }
    }
}
