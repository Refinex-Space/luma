package sample;

/**
 * 在应用模块以同一个实现满足专用化的父类方法和独立接口契约。
 *
 * @author refinex
 */
public class ReportFormatter extends TextFormatter implements Audit {
    /**
     * 显式调用直接父类的构造器。
     */
    public ReportFormatter() {
        super();
    }

    /**
     * 保留正文内容并清理两端的空白。
     *
     * @param value 非空的报表标题
     * @return 可展示的报表标题
     */
    @Override
    public String format(String value) {
        return normalize(value);
    }

    /**
     * 复用基类的十进制数量格式。
     *
     * @param count 报表中的记录数
     * @return 基类格式化后的数量
     */
    @Override
    public String format(int count) {
        return super.format(count);
    }

    /**
     * 将报表的文本策略作为独立审阅函数提供。
     *
     * @return 可供其他视图复用的审阅函数
     */
    public Audit asAudit() {
        return value -> normalize(value);
    }

    /**
     * 在不参与覆盖的私有方法中完成空白处理。
     *
     * @param title 原始标题
     * @return 去除首尾空白后的标题
     */
    private String normalize(String title) {
        return title.strip();
    }
}
