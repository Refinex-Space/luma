package sample;

/**
 * 对外展示客户信息，属性名与客户数据中的姓名字段有意不同。
 *
 * @param displayName 显示在客户列表中的姓名
 * @author refinex
 */
public record CustomerView(String displayName) {
}
