package policy;

/**
 * 提供商店和单件商品共用的计价规则，金额单位为分。
 *
 * @author refinex
 */
public final class OrderService {
    /**
     * 计价不需要保存订单状态，调用方只通过静态方法访问。
     */
    private OrderService() {
    }

    /**
     * 根据订单的实际商品件数计费。
     *
     * @param count 非负件数
     * @param unitPrice 单件价格，以分为单位
     * @return 订单总额，以分为单位
     * @throws ArithmeticException 总额超出整数范围时抛出
     */
    public static int charge(int count, int unitPrice) {
        return Math.multiplyExact(count, unitPrice);
    }

    /**
     * 单件商品无需传入数量即可获取价格。
     *
     * @param unitPrice 标价，以分为单位
     * @return 单件商品的应付金额，以分为单位
     */
    public static int charge(int unitPrice) {
        return charge(1, unitPrice);
    }
}
