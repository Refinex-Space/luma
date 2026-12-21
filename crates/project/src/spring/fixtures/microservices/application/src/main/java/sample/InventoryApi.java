package sample;

import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;

/**
 * 库存查询路径由父接口声明，客户端另外指定服务和前缀。
 *
 * @author refinex
 */
public interface InventoryApi {
    /**
     * 在下单前读取指定商品的库存。
     *
     * @param sku 商品编码
     * @return 可订购件数
     */
    @GetMapping("/stock/{sku}")
    int stock(@PathVariable("sku") String sku);
}
