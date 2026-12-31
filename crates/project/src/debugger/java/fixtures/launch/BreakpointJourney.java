package sample.launch;

/**
 * 用三轮独立的栈帧验证调试器只在一次性断点首次命中时暂停。
 *
 * @author refinex
 */
public final class BreakpointJourney {
    /**
     * 调试样例只通过静态入口运行，避免额外的实例初始化暂停点。
     */
    private BreakpointJourney() {
    }

    /**
     * 依次累加一到三，在循环结束后提供可检查的结果与正常退出信号。
     *
     * @param arguments 启动器提供的参数，本样例不依赖外部配置
     * @throws IllegalStateException 如果调试过程中改变了预期的累加结果
     */
    public static void main(String[] arguments) {
        int total = 0;
        for (int round = 1; round <= 3; round++) {
            total = add(total, round);
        }
        System.out.println("total=" + total);
        if (total != 6) {
            throw new IllegalStateException("unexpected total");
        }
    }

    /**
     * 每轮都经过同一可执行行，使重复命中和跳过首次命中可以分别观测。
     *
     * @param total 前几轮已累加的结果
     * @param round 本轮从一开始的编号
     * @return 加上本轮编号的结果
     */
    private static int add(int total, int round) {
        int updated = total + round;
        return updated;
    }
}
