package sample;

/**
 * 验证构造器委托和函数式接口中的重载选择，避免将调用处当成父级声明。
 *
 * @author refinex
 */
public final class PrintFormatter extends ReportFormatter {
    /**
     * 隐式调用报表格式化器的无参构造器。
     */
    public PrintFormatter() {
    }

    /**
     * 经过本类的另一个构造器再初始化父类。
     *
     * @param copies 打印份数
     * @throws IllegalArgumentException 打印份数小于一时抛出
     */
    public PrintFormatter(int copies) {
        this();
        if (copies < 1) {
            throw new IllegalArgumentException("copies");
        }
    }

    /**
     * 使用字符串重载实现隐式绑定的函数式接口方法。
     *
     * @return 用于打印前审阅的格式化操作
     */
    public Audit review() {
        return this::format;
    }
}
