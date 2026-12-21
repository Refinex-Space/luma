package sample;

import org.springframework.context.annotation.Bean;
import org.springframework.context.annotation.Configuration;
import org.springframework.web.reactive.function.server.RouterFunction;
import org.springframework.web.reactive.function.server.RouterFunctions;
import org.springframework.web.reactive.function.server.ServerResponse;

/**
 * 为商品查询提供独立的 WebFlux 函数式路由。
 *
 * @author refinex
 */
@Configuration(value = "itemRoutesConfiguration", proxyBeanMethods = false)
public final class ItemRoutes {
    /**
     * 使用与路由 Bean 不同的配置名称，避免覆盖工厂方法的注册项。
     */
    public ItemRoutes() {
    }

    /**
     * 将单个商品的 GET 请求交给独立组件处理。
     *
     * @param handler 从路径中提取商品标识的处理器
     * @return 仅接受指定路径和方法的路由
     */
    @Bean
    public RouterFunction<ServerResponse> itemRoutes(ItemHandler handler) {
        return RouterFunctions.route()
                .GET("/fn/items/{id}", handler::getItem)
                .build();
    }
}
