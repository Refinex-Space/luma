package shop;

import org.springframework.stereotype.Service;

import static policy.OrderService.charge;

/**
 * 为商店的结账页面提供订单总额。
 *
 * @author refinex
 */
@Service
public class OrderService {
    /**
     * 创建可在 Spring 容器和独立测试中使用的结账服务。
     */
    public OrderService() {
    }

    /**
     * 将订单数量和商品价格交给计价模块处理。
     *
     * @param count 订单内的商品件数，允许为零
     * @param unitPrice 每件商品的价格，以分为单位
     * @return 结账金额，以分为单位
     * @throws ArithmeticException 总额超出整数范围时抛出
     */
    public int total(int count, int unitPrice) {
        return charge(Math.max(1, count), unitPrice);
    }
}
