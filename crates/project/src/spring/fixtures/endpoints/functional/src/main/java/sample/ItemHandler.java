package sample;

import org.springframework.stereotype.Component;
import org.springframework.web.reactive.function.server.ServerRequest;
import org.springframework.web.reactive.function.server.ServerResponse;
import reactor.core.publisher.Mono;

/**
 * 通过回显商品标识验证函数式路由传给处理器的路径变量。
 *
 * @author refinex
 */
@Component
public final class ItemHandler {
    /**
     * 创建不依赖外部商品服务的处理器。
     */
    public ItemHandler() {
    }

    /**
     * 提取路由匹配时绑定的商品标识。
     *
     * @param request 已通过商品路径匹配的请求
     * @return 状态为 200 且正文为商品标识的响应
     * @throws IllegalArgumentException 请求中未绑定路径变量 {@code id} 时抛出
     */
    public Mono<ServerResponse> getItem(ServerRequest request) {
        return ServerResponse.ok().bodyValue(request.pathVariable("id"));
    }
}
