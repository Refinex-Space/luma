/**
 * 为单个本地诊断请求提供隔离目标。只等候父进程关闭输入，不接收业务参数。
 *
 * @author refinex
 */
public final class LiveSample {
    /**
     * 禁止创建实例，避免采集期间引入额外对象。
     */
    private LiveSample() {
    }

    /**
     * 输出自身进程号供父进程核实，读到输入结束后返回。
     *
     * @param args 启动器传入的空参数数组
     * @throws java.io.IOException 等待父进程信号时输入管道出现故障
     */
    public static void main(String[] args) throws java.io.IOException {
        System.out.println(ProcessHandle.current().pid());
        System.in.read();
    }
}
