package probe;

import com.fasterxml.jackson.core.JsonProcessingException;
import org.springframework.util.ClassUtils;
import org.springframework.web.bind.annotation.RequestMethod;
import org.springframework.web.servlet.mvc.method.RequestMappingInfo;
import org.springframework.web.servlet.mvc.method.annotation.RequestMappingHandlerMapping;
import sample.ItemController;

/**
 * 在只加载 Servlet 栈的进程中采集 Spring MVC 的注册结果。
 *
 * @author refinex
 */
public final class MvcProbe {
    /**
     * 只允许从独立进程入口执行对照。
     */
    private MvcProbe() {
    }

    /**
     * 初始化 MVC 注解映射，再登记一条未由注解暴露的路由。
     *
     * @param arguments 启动参数，样本不读取命令行配置
     * @throws JsonProcessingException 结果无法编码为 JSON 时抛出
     * @throws IllegalStateException 注册表发生意外变化或重复映射未被拒绝时抛出
     */
    public static void main(String[] arguments) throws JsonProcessingException {
        MappingProbe.run(
                "mvc", context -> {
                    RequestMappingHandlerMapping mapping = new RequestMappingHandlerMapping();
                    mapping.setApplicationContext(context);
                    mapping.afterPropertiesSet();
                    return MappingProbe.capture(
                            mapping::getHandlerMethods,
                            () -> mapping.registerMapping(
                                    RequestMappingInfo.paths("/runtime/only")
                                            .methods(RequestMethod.GET)
                                            .options(mapping.getBuilderConfiguration())
                                            .build(),
                                    context.getBean(ItemController.class),
                                    ClassUtils.getMethod(ItemController.class, "dynamic")
                            ),
                            (info, handler) -> MappingProbe.describe(
                                    handler,
                                    info.getPatternValues(),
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
