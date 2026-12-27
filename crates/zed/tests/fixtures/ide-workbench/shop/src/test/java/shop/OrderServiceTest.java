package shop;

import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;

/**
 * 从商店入口验证按件计费，避免只测到同名的底层计价类。
 *
 * @author refinex
 */
class OrderServiceTest {
    /**
     * 为每个订单场景提供独立的测试实例。
     */
    OrderServiceTest() {
    }

    /**
     * 空订单不得收取第一件商品的费用。
     */
    @Test
    void emptyOrder() {
        assertEquals(0, new OrderService().total(0, 1200));
    }

    /**
     * 变更后仍须按实际件数收取非空订单的费用。
     */
    @Test
    void regularOrder() {
        assertEquals(2400, new OrderService().total(2, 1200));
    }
}
