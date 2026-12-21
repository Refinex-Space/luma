import com.sun.management.HotSpotDiagnosticMXBean;
import jdk.jfr.Event;
import jdk.jfr.Recording;

import javax.management.ObjectName;
import java.lang.management.ManagementFactory;
import java.lang.ref.Reference;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.concurrent.CountDownLatch;

/**
 * 在一次性测试 JVM 内生成可交叉核对的三份转储，无需附加到其他进程。
 *
 * @author refinex
 */
public final class DumpFixture {
    /**
     * 仅从命令行创建独立样本。
     */
    private DumpFixture() {
    }

    /**
     * 保留数量已知的对象，方便核对普通对象和基本类型数组的直方图。
     *
     * @param bytes 仅用于保持数组可达的占位数据
     * @author refinex
     */
    private record Payload(byte[] bytes) {
    }

    /**
     * 自定义事件应计入总数，但事件名不得返回给宿主。
     *
     * @author refinex
     */
    private static final class PrivateMarker extends Event {
        /**
         * 每份录制仅提交一个标记。
         */
        private PrivateMarker() {
        }
    }

    /**
     * 让两个守护线程分别持有各自的监视器，再等待对方的监视器。
     *
     * @param first 当前线程先持有的监视器
     * @param second 对方先持有的监视器
     * @param ready 双方都持有第一个监视器时放行
     */
    private static void block(Object first, Object second, CountDownLatch ready) {
        Thread thread = new Thread(
                () -> {
                    synchronized (first) {
                        ready.countDown();
                        try {
                            ready.await();
                        } catch (InterruptedException exception) {
                            Thread.currentThread().interrupt();
                            return;
                        }
                        synchronized (second) {
                            throw new AssertionError("expected contention");
                        }
                    }
                }, "private-thread-marker"
        );
        thread.setDaemon(true);
        thread.start();
    }

    /**
     * 通过本进程的诊断 MBean 取得 HotSpot 原生线程转储。
     *
     * @return 含一个已由 JVM 确认的 Java 死锁的完整转储
     * @throws IllegalStateException 超过观察期限仍未检测到监视器死锁时抛出
     * @throws Exception 测试线程被中断或诊断命令不可用时抛出
     */
    private static String threadDump() throws Exception {
        Object first = new Object();
        Object second = new Object();
        CountDownLatch ready = new CountDownLatch(2);
        block(first, second, ready);
        block(second, first, ready);
        for (int attempt = 0; attempt < 500; attempt++) {
            if (ManagementFactory.getThreadMXBean().findMonitorDeadlockedThreads() != null) {
                return (String) ManagementFactory.getPlatformMBeanServer().invoke(
                        new ObjectName("com.sun.management:type=DiagnosticCommand"),
                        "threadPrint",
                        new Object[]{new String[]{"-l"}},
                        new String[]{String[].class.getName()}
                );
            }
            Thread.sleep(10);
        }
        throw new IllegalStateException("deadlock was not observed");
    }

    /**
     * 在新的私有目录中写入样本，保持测试对象存活至堆转储完成。
     *
     * @param arguments 首项为尚不存在的测试输出目录，可追加 {@code --large} 验证大文件取消
     * @throws Exception 目录已存在、录制或本进程转储失败时抛出
     */
    public static void main(String[] arguments) throws Exception {
        Path output = Files.createDirectory(Path.of(arguments[0]));
        boolean large = arguments.length == 2 && "--large".equals(arguments[1]);
        Payload[] retained = new Payload[large ? 1_048_576 : 16_384];
        try (Recording recording = new Recording()) {
            recording.enable("jdk.GarbageCollection");
            recording.enable("jdk.GCHeapSummary");
            recording.enable(PrivateMarker.class);
            recording.start();
            Arrays.setAll(retained, index -> new Payload(new byte[128]));
            new PrivateMarker().commit();
            System.gc();
            recording.stop();
            recording.dump(output.resolve("sample.jfr"));
        }

        Files.writeString(output.resolve("threads.txt"), threadDump());
        ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean.class)
                .dumpHeap(output.resolve("sample.hprof").toString(), true);
        Reference.reachabilityFence(retained);
    }
}
