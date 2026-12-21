package sample;

import org.springframework.cloud.context.config.annotation.RefreshScope;
import org.springframework.stereotype.Service;

/**
 * 订单处理使用可刷新的作用域，远程调用位置与接口映射分开。
 *
 * @author refinex
 */
@Service
@RefreshScope
public class OrderService {
    /**
     * 通过继承的库存契约访问远端服务。
     */
    private final InventoryClient inventory;

    /**
     * 注入库存客户端，允许隔离测试替换远端实现。
     *
     * @param inventory 当前环境的库存客户端
     */
    public OrderService(InventoryClient inventory) {
        this.inventory = inventory;
    }

    /**
     * 查询本次下单的库存上限。
     *
     * @param sku 商品编码
     * @return 客户端报告的可订购件数
     */
    public int placeOrder(String sku) {
        return inventory.stock(sku);
    }
}
