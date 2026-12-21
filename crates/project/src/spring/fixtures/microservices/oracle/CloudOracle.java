package sample;

import org.springframework.beans.factory.annotation.Qualifier;
import org.springframework.cloud.client.discovery.EnableDiscoveryClient;
import org.springframework.cloud.client.loadbalancer.LoadBalanced;
import org.springframework.cloud.context.config.annotation.RefreshScope;
import org.springframework.cloud.openfeign.EnableFeignClients;
import org.springframework.cloud.openfeign.FeignClient;
import org.springframework.cloud.openfeign.support.SpringMvcContract;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import org.springframework.context.annotation.Scope;
import org.springframework.core.annotation.AnnotatedElementUtils;
import org.springframework.core.env.MapPropertySource;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestMethod;
import org.springframework.web.client.RestTemplate;

import java.util.Map;
import java.util.Set;
import java.util.TreeSet;

/**
 * 只对受控测试类调用真实注册器和 Feign 契约，既不生成网络请求也不加载工作树中的应用。
 *
 * @author refinex
 */
@EnableFeignClients(clients = {InventoryClient.class, CloudOracle.Catalog.class})
public final class CloudOracle {
    /**
     * 限定入口由 Spring 注册配置类，避免直接构造运行客户端。
     */
    public CloudOracle() {
    }

    /**
     * 检查注解位于字段时的声明归属。
     */
    @LoadBalanced
    private RestTemplate template;

    /**
     * 同时覆盖作用域方法与负载均衡参数的源码位置。
     *
     * @param client 具备服务解析能力的 HTTP 客户端
     * @return 刷新后交给调用方的客户端
     */
    @RefreshScope
    public RestTemplate configure(@LoadBalanced RestTemplate client) {
        this.template = client;
        return template;
    }

    /**
     * 只供读取器检查静态调用解析，真实框架验证不执行此方法。
     *
     * @param catalog 包含多个同名方法的客户端
     * @param sku 用于选中字符串重载的商品编码
     * @return 两种重载结果和本地默认值的组合
     */
    public String lookup(Catalog catalog, String sku) {
        return catalog.find(sku) + catalog.find(7) + catalog.local();
    }

    /**
     * 检查名称别名、直连地址和无斜杠前缀下的重载映射。
     *
     * @author refinex
     */
    @FeignClient(value = "catalog", url = "catalog.invalid", path = "v1/")
    public interface Catalog {
        /**
         * 测试省略 HTTP 方法时的默认值。
         *
         * @return 可用商品数量
         */
        @RequestMapping(path = "count")
        int count();

        /**
         * 固定字符串重载的请求方法。
         *
         * @param sku 商品编码
         * @return 商品名称
         */
        @GetMapping(path = "/by-code/{sku}")
        String find(@PathVariable("sku") String sku);

        /**
         * 整数重载的路径和请求方法与同名字符串方法不同。
         *
         * @param id 商品编号
         * @return 商品名称
         */
        @PostMapping("/by-id/{id}")
        String find(@PathVariable("id") int id);

        /**
         * 默认方法在本地执行，不应作为远端路由。
         *
         * @return 本地常量
         */
        @GetMapping("/local")
        default int local() {
            return 1;
        }
    }

    /**
     * 一个请求同时声明两个路径，供真实契约校验失败用。
     *
     * @author refinex
     */
    @FeignClient("paths")
    public interface TwoPaths {
        /**
         * 让服务端合法的多路径用法落到客户端契约上。
         *
         * @return 服务端响应
         */
        @GetMapping({"/one", "/two"})
        int ambiguous();
    }

    /**
     * 让真实契约判定无法唯一选择动词的请求。
     *
     * @author refinex
     */
    @FeignClient("verbs")
    public interface TwoVerbs {
        /**
         * 同一路径请求两种动词。
         *
         * @return 服务端响应
         */
        @RequestMapping(path = "/ambiguous", method = {RequestMethod.GET, RequestMethod.POST})
        int ambiguous();
    }

    /**
     * 检验 Feign 对类级 MVC 路径约束与控制器语义的差异。
     *
     * @author refinex
     */
    @FeignClient("controller")
    @RequestMapping("/controller")
    public interface ControllerStyle {
        /**
         * 此映射单独合法，所属接口的类级路径将导致拒绝。
         *
         * @return 服务端响应
         */
        @GetMapping("/stock")
        int available();
    }

    /**
     * 检查派生接口重新声明方法并移除映射时的实际契约。
     *
     * @author refinex
     */
    @FeignClient("overridden")
    public interface OverrideWithoutMapping extends InventoryApi {
        /**
         * {@inheritDoc}
         */
        @Override
        int stock(String sku);
    }

    /**
     * 在不启动服务的前提下同时检查实际注解、注册元数据和方法映射。
     *
     * @param arguments 启动器保留参数
     * @throws NoSuchMethodException 订单样例移除了客户端工厂方法时抛出
     * @throws AssertionError 与真实框架结果不一致时抛出
     */
    public static void main(String[] arguments) throws NoSuchMethodException {
        var factory = OrderApplication.class.getDeclaredMethod("restTemplate");
        var scope = AnnotatedElementUtils.findMergedAnnotation(OrderService.class, Scope.class);
        if (!factory.isAnnotationPresent(LoadBalanced.class)
                || !AnnotatedElementUtils.hasAnnotation(factory, Qualifier.class)
                || !OrderApplication.class.isAnnotationPresent(EnableDiscoveryClient.class)
                || !OrderApplication.class.isAnnotationPresent(EnableFeignClients.class)
                || scope == null || !"refresh".equals(scope.value())) {
            throw new AssertionError("Unexpected marker annotations");
        }
        var orders = new OrderService(new InventoryController()::stock);
        if (orders.placeOrder("sample") != 7) {
            throw new AssertionError("Inherited call was not forwarded");
        }
        try (var context = new AnnotationConfigApplicationContext()) {
            context.getEnvironment().getPropertySources().addFirst(
                    new MapPropertySource("test", Map.of("inventory.service", "inventory-test"))
            );
            context.register(CloudOracle.class);
            context.refresh();
            verify(
                    context, InventoryClient.class, "inventory-test", "stockClient", false,
                    Set.of("GET /api/stock/{sku}")
            );
            verify(
                    context, Catalog.class, "catalog", "catalog", true,
                    Set.of("GET /v1/count", "GET /v1/by-code/{sku}", "POST /v1/by-id/{id}")
            );
        }
        for (var type : Set.of(
                TwoPaths.class, TwoVerbs.class, ControllerStyle.class,
                OverrideWithoutMapping.class
        )) {
            try {
                new SpringMvcContract().parseAndValidateMetadata(type);
                throw new AssertionError("Expected contract rejection " + type.getSimpleName());
            } catch (IllegalStateException | IllegalArgumentException rejected) {
                System.out.println("rejected " + type.getSimpleName());
            }
        }
    }

    /**
     * 读取注册器解析出的客户端属性，再由 SpringMvcContract 构建请求模板。
     *
     * @param context 只注册测试契约的隔离上下文
     * @param type 已注册的客户端接口
     * @param name 预期服务标识
     * @param contextId 预期客户端配置标识
     * @param fixed 是否声明直连地址
     * @param expected 含客户端前缀的请求方法和路径集合
     * @throws AssertionError 属性或方法模板不一致时抛出
     */
    private static void verify(
            AnnotationConfigApplicationContext context, Class<?> type, String name,
            String contextId, boolean fixed, Set<String> expected
    ) {
        var properties = context.getBeanDefinition(type.getName()).getPropertyValues();
        if (!name.equals(properties.get("name")) || !contextId.equals(properties.get("contextId"))
                || fixed != !((String) properties.get("url")).isBlank()) {
            throw new AssertionError("Unexpected client metadata " + type.getSimpleName());
        }
        var actual = new TreeSet<String>();
        for (var method : new SpringMvcContract().parseAndValidateMetadata(type)) {
            var request = method.template();
            actual.add(request.method() + " " + properties.get("path") + request.path());
        }
        if (!actual.equals(expected)) {
            throw new AssertionError("Unexpected mappings " + type.getSimpleName());
        }
        for (var mapping : actual) {
            System.out.println(type.getSimpleName() + " " + mapping);
        }
    }
}
