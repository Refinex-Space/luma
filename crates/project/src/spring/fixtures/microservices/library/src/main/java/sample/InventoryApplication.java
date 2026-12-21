package sample;

import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;

/**
 * 为库存服务提供独立于订单模块的启动入口。
 *
 * @author refinex
 */
@SpringBootApplication
public class InventoryApplication {
    /**
     * 允许 Spring 以无参构造器实例化库存模块的配置类。
     */
    public InventoryApplication() {
    }

    /**
     * 按库存模块自己的配置启动服务。
     *
     * @param arguments 要传给 Spring Boot 的启动选项
     */
    public static void main(String[] arguments) {
        SpringApplication.run(InventoryApplication.class, arguments);
    }
}
