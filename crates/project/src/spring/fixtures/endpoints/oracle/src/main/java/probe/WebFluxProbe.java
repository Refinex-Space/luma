package probe;

import com.fasterxml.jackson.core.JsonProcessingException;
import org.springframework.util.ClassUtils;
import org.springframework.web.bind.annotation.RequestMethod;
import org.springframework.web.reactive.result.method.RequestMappingInfo;
import org.springframework.web.reactive.result.method.annotation.RequestMappingHandlerMapping;
import sample.ItemController;

/**
 * 在只加载响应式 Web 栈的进程中采集注解式控制器的注册结果。
 *
 * @author refinex
 */
public final class WebFluxProbe {
    /**
     * 只允许从独立进程入口执行对照。
     */
    private WebFluxProbe() {
    }

    /**
     * 初始化 WebFlux 注解映射，并从解析后的路径模式中提取结果。
     *
     * @param arguments 启动参数，样本不读取命令行配置
     * @throws JsonProcessingException 结果无法编码为 JSON 时抛出
     * @throws IllegalStateException 注册表发生意外变化或重复映射未被拒绝时抛出
     */
    public static void main(String[] arguments) throws JsonProcessingException {
        MappingProbe.run(
                "webflux", context -> {
                    RequestMappingHandlerMapping mapping = new RequestMappingHandlerMapping();
                    mapping.setApplicationContext(context);
                    mapping.afterPropertiesSet();
                    return MappingProbe.capture(
                            mapping::getHandlerMethods,
                            () -> mapping.registerMapping(
                                    RequestMappingInfo.paths("/runtime/only")
                                            .methods(RequestMethod.GET)
                                            .build(),
                                    context.getBean(ItemController.class),
                                    ClassUtils.getMethod(ItemController.class, "dynamic")
                            ),
                            (info, handler) -> MappingProbe.describe(
                                    handler,
                                    info.getPatternsCondition().getPatterns(),
                                    info.getMethodsCondition().getMethods(),
                                    info.getParamsCondition().getExpressions(),
                                    info.getHeadersCondition().getExpressions(),
                                    info.getConsumesCondition().getExpressions(),
                                    info.getProducesCondition().getExpressions()
                            )
                    );
                }
        );
    }
}
