package sample.launch;

/**
 * 在同一源码行调用两个有独立栈帧的方法，用返回值核对调试器实际进入的目标。
 *
 * @author refinex
 */
public final class DebugJourney {
    /**
     * 隔离工程通过静态入口启动，不需要创建实例。
     */
    private DebugJourney() {
    }

    /**
     * 计算确定的总额，正常运行时记录结果，异常用例额外触发未捕获异常。
     *
     * @param arguments 第一个参数为 {@code --uncaught} 时启用异常分支
     * @throws IllegalStateException 选中异常分支且总额达到复核阈值时
     */
    public static void main(String[] arguments) {
        int base = 20;
        System.out.println("before total");
        int total = debit(base) + credit(base);
        System.out.println("total=" + total);
        if (arguments.length > 0 && "--uncaught".equals(arguments[0])) {
            review(total);
        }
        System.out.println("after review");
    }

    /**
     * 计算左侧调用的扣款结果，用来区分普通步入和指定调用步入。
     *
     * @param amount 进入扣款方法前的数值
     * @return 扣除两单位后的数值
     */
    private static int debit(int amount) {
        return amount - 2;
    }

    /**
     * 在第二个调用的栈帧中保留局部变量，供单步和变量求值使用。
     *
     * @param amount 进入入账方法前的数值
     * @return 加上四单位后的数值
     */
    private static int credit(int amount) {
        int adjusted = amount + 4;
        return adjusted;
    }

    /**
     * 让异常断点命中独立栈帧，调用者仍然有可检查的总额变量。
     *
     * @param total 两次调用的结果之和
     * @throws IllegalStateException 总额达到四十二单位时
     */
    private static void review(int total) {
        if (total >= 42) {
            throw new IllegalStateException("review total " + total);
        }
    }
}
