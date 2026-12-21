package sample;

import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.cloud.client.discovery.EnableDiscoveryClient;
import org.springframework.cloud.client.loadbalancer.LoadBalanced;
import org.springframework.cloud.openfeign.EnableFeignClients;
import org.springframework.context.annotation.Bean;
import org.springframework.web.client.RestTemplate;

/**
 * 订单应用单独启动，库存服务只通过远程契约访问。
 *
 * @author refinex
 */
@SpringBootApplication
@EnableDiscoveryClient
@EnableFeignClients(clients = InventoryClient.class)
public class OrderApplication {
    /**
     * 允许 Spring 以无参构造器实例化订单模块的配置类。
     */
    public OrderApplication() {
    }

    /**
     * 让运行配置能够单独选择订单服务的入口。
     *
     * @param arguments 要传给 Spring Boot 的启动选项
     */
    public static void main(String[] arguments) {
        SpringApplication.run(OrderApplication.class, arguments);
    }

    /**
     * 声明用于按服务名称发送请求的同步客户端。
     *
     * @return 可由 Spring Cloud 追加拦截器的客户端
     */
    @Bean
    @LoadBalanced
    public RestTemplate restTemplate() {
        return new RestTemplate();
    }
}
