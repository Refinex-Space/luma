package sample;

import java.io.FileInputStream;
import java.io.IOException;
import java.nio.file.Path;
import java.util.Random;

/**
 * 为离线质量检查提供只读的静态输入。测试不调用这些方法，也不创建文件或线程。
 *
 * @author refinex
 */
public final class ReviewCases {
    /**
     * 禁止创建实例，所有样例均为独立的分析目标。
     */
    private ReviewCases() {
    }

    /**
     * 故意省略关闭操作，验证分析器能识别需要释放的资源。
     *
     * @param path 分析时作为输入源的假想位置
     * @return 第一个字节或表示结束的负值
     * @throws IOException 若实际调用时无法打开或读取输入流
     */
    public static int firstByte(Path path) throws IOException {
        FileInputStream stream = new FileInputStream(path.toFile());
        return stream.read();
    }

    /**
     * 单次等待用于验证条件循环规则，分析过程不实际阻塞线程。
     *
     * @param monitor 等待条件所在的非空监视器
     * @throws InterruptedException 若实际调用时等待中的线程收到中断信号
     */
    public static void waitOnce(Object monitor) throws InterruptedException {
        synchronized (monitor) {
            monitor.wait();
        }
    }

    /**
     * 普通随机分桶无需保密性，用于验证安全热点仍需结合用途复核。
     *
     * @param count 可用的分桶数量，必须为正
     * @return 从零开始的桶序号
     * @throws IllegalArgumentException 若分桶数量不为正
     */
    public static int chooseBucket(int count) {
        return new Random().nextInt(count);
    }
}
