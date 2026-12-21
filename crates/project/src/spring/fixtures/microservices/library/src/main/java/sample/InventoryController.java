package sample;

import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RestController;

/**
 * 暴露与订单模块客户端契约对应的服务端映射。
 *
 * @author refinex
 */
@RestController
@RequestMapping("/api")
public class InventoryController {
    /**
     * 允许测试在不启动 Spring 的情况下直接使用库存接口。
     */
    public InventoryController() {
    }

    /**
     * 使用固定库存避免在测试中访问真实数据库。
     *
     * @param sku 商品编码
     * @return 示例商品可订购七件，其他编码返回零
     */
    @GetMapping("/stock/{sku}")
    public int stock(@PathVariable("sku") String sku) {
        return "sample".equals(sku) ? 7 : 0;
    }
}
