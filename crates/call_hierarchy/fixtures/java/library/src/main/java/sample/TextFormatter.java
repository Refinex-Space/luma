package sample;

/**
 * 仅绑定泛型实参，不声明新的格式化方法，供跨模块层级遍历验证。
 *
 * @author refinex
 */
public abstract class TextFormatter extends AbstractFormatter<String> {
    /**
     * 把统一的文本约束传递给应用模块。
     */
    protected TextFormatter() {
        super();
    }
}
