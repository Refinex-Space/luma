package sample;

import org.springframework.cloud.openfeign.FeignClient;

/**
 * 允许部署环境替换库存服务名，同时保持客户端的独立配置标识。
 *
 * @author refinex
 */
@FeignClient(name = "${inventory.service:inventory}", contextId = "stockClient", path = "/api")
public interface InventoryClient extends InventoryApi {
}
