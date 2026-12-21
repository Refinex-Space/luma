package sample;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import org.springframework.http.HttpMethod;
import org.springframework.mock.http.server.reactive.MockServerHttpRequest;
import org.springframework.mock.web.server.MockServerWebExchange;
import org.springframework.web.reactive.function.server.HandlerStrategies;
import org.springframework.web.reactive.function.server.RouterFunction;
import org.springframework.web.reactive.function.server.RouterFunctions;
import org.springframework.web.server.WebHandler;
import org.springframework.web.server.handler.ExceptionHandlingWebHandler;
import org.springframework.web.util.pattern.PathPattern;

import java.time.Duration;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.Map;

/**
 * 在隔离进程中使用 WebFlux 的请求匹配和响应写入流程核对函数式路由。
 *
 * @author refinex
 */
public final class FunctionalRouteProbe {
    /**
     * 只允许通过独立进程入口运行内存请求。
     */
    private FunctionalRouteProbe() {
    }

    /**
     * 由 Spring 创建路由与处理器，导出正常路径及错误动词和路径的响应。
     *
     * @param arguments 启动参数，探针只使用内置样例
     * @throws JsonProcessingException 请求记录无法编码为 JSON 时抛出
     * @throws IllegalStateException 请求处理或响应体读取超时时抛出
     */
    public static void main(String[] arguments) throws JsonProcessingException {
        try (AnnotationConfigApplicationContext context = new AnnotationConfigApplicationContext(
                ItemRoutes.class,
                ItemHandler.class
        )) {
            RouterFunction<?> router = context.getBean("itemRoutes", RouterFunction.class);
            HandlerStrategies strategies = HandlerStrategies.withDefaults();
            WebHandler handler = new ExceptionHandlingWebHandler(
                    RouterFunctions.toWebHandler(router, strategies),
                    strategies.exceptionHandlers()
            );

            Map<String, Object> result = new LinkedHashMap<>();
            result.put("routers", context.getBeanNamesForType(RouterFunction.class));
            result.put("handlers", context.getBeanNamesForType(ItemHandler.class));
            result.put(
                    "requests", Arrays.asList(
                            exchange(handler, HttpMethod.GET, "/fn/items/42"),
                            exchange(handler, HttpMethod.GET, "/fn/items/A-7"),
                            exchange(handler, HttpMethod.POST, "/fn/items/42"),
                            exchange(handler, HttpMethod.GET, "/fn/items"),
                            exchange(handler, HttpMethod.GET, "/fn/items/42/extra")
                    )
            );
            System.out.println(new ObjectMapper().writeValueAsString(result));
        }
    }

    /**
     * 通过模拟的服务端交换对象读取真实匹配模式、路径变量和响应正文。
     *
     * @param handler 使用默认 WebFlux 异常处理策略的路由适配器
     * @param method 模拟请求的 HTTP 方法
     * @param path 模拟请求的相对路径
     * @return 当前请求的匹配结果，未命中时路径模式为空
     * @throws IllegalStateException 请求处理或响应体读取超过五秒时抛出
     */
    private static Map<String, Object> exchange(
            WebHandler handler,
            HttpMethod method,
            String path
    ) {
        MockServerWebExchange exchange = MockServerWebExchange.from(
                MockServerHttpRequest.method(method, path)
        );
        Duration timeout = Duration.ofSeconds(5);
        handler.handle(exchange).block(timeout);
        PathPattern pattern = exchange.getAttribute(RouterFunctions.MATCHING_PATTERN_ATTRIBUTE);

        Map<String, Object> record = new LinkedHashMap<>();
        record.put("method", exchange.getRequest().getMethodValue());
        record.put("path", exchange.getRequest().getPath().value());
        record.put("pattern", pattern == null ? null : pattern.getPatternString());
        record.put(
                "variables",
                exchange.getAttribute(RouterFunctions.URI_TEMPLATE_VARIABLES_ATTRIBUTE)
        );
        record.put("status", exchange.getResponse().getRawStatusCode());
        record.put("body", exchange.getResponse().getBodyAsString().block(timeout));
        return record;
    }
}
