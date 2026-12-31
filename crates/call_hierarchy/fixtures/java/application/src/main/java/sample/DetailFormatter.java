package sample;

/**
 * 在具体报表下再覆盖文本方法，用于验证从中间节点转向子级。
 *
 * @author refinex
 */
public final class DetailFormatter extends ReportFormatter {
    /**
     * 使用直接父类的默认报表配置。
     */
    public DetailFormatter() {
        super();
    }

    /**
     * 在清理后的正文前增加明细标志。
     *
     * @param value 非空的明细标题
     * @return 带有明细标志的标题
     */
    @Override
    public String format(String value) {
        return "· " + super.format(value);
    }
}
