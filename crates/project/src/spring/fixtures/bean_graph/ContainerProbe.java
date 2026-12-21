package sample;

import com.fasterxml.jackson.databind.ObjectMapper;
import org.springframework.beans.factory.BeanCreationException;
import org.springframework.beans.factory.FactoryBean;
import org.springframework.beans.factory.NoUniqueBeanDefinitionException;
import org.springframework.beans.factory.config.ConfigurableListableBeanFactory;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import org.springframework.core.SpringVersion;
import org.springframework.core.env.MapPropertySource;

import java.io.IOException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;

/**
 * 用独立的真实容器读取注入结果，避免由静态候选顺序反推运行时选择。
 *
 * @author refinex
 */
public final class ContainerProbe {
    /**
     * 入口和测量方法均无实例状态，禁止容器将探针误当成可实例化的组件。
     */
    private ContainerProbe() {
    }

    /**
     * 逐一创建四组环境，再单独关闭循环引用，向标准输出写入一份 JSON。
     *
     * @param arguments 不读取命令行参数，环境选择只取固定的样本值
     * @throws IOException 无法序列化观测结果时抛出
     * @throws ReflectiveOperationException 夹具类型或被观测字段缺失、不可访问时抛出
     * @throws IllegalStateException 注入实例未在当前容器的单例表中找到时抛出
     */
    public static void main(String[] arguments) throws IOException, ReflectiveOperationException {
        Map<String, Object> report = new LinkedHashMap<>();
        report.put("spring", SpringVersion.getVersion());
        report.put("java", System.getProperty("java.version"));
        List<Map<String, Object>> states = new ArrayList<>();
        for (String profile : Arrays.asList("dev", "prod")) {
            for (boolean enabled : new boolean[]{true, false}) {
                states.add(observe(profile, enabled));
            }
        }
        report.put("states", states);
        report.put("cycleDisabled", rejectCycle());
        new ObjectMapper().writeValue(System.out, report);
    }

    /**
     * 只扫描样本包，记录实际创建的依赖、按类型获得的候选及工厂显式取值结果。
     *
     * @param profile 本轮唯一激活的环境
     * @param enabled 独立控制附加路由的属性值
     * @return 本轮容器中按实例身份核对的注入结果及异常类型
     * @throws ReflectiveOperationException 夹具类型或被观测字段缺失、不可访问时抛出
     * @throws IllegalStateException 注入实例未在当前容器的单例表中找到时抛出
     */
    private static Map<String, Object> observe(String profile, boolean enabled)
            throws ReflectiveOperationException {
        try (AnnotationConfigApplicationContext context = new AnnotationConfigApplicationContext()) {
            context.getEnvironment().setActiveProfiles(profile);
            context.getEnvironment().getPropertySources().addFirst(new MapPropertySource(
                    "fixture",
                    Collections.singletonMap("probe.enabled", Boolean.toString(enabled))
            ));
            context.getDefaultListableBeanFactory().setAllowCircularReferences(true);
            context.scan("sample");
            context.refresh();

            ConfigurableListableBeanFactory factory = context.getBeanFactory();
            Map<String, Object> state = new LinkedHashMap<>();
            state.put("profiles", context.getEnvironment().getActiveProfiles());
            state.put(
                    "enabled",
                    context.getEnvironment().getProperty("probe.enabled", Boolean.class)
            );
            state.put("routes", context.getBeanNamesForType(Class.forName("sample.Route")));
            state.put("codecs", context.getBeanNamesForType(Class.forName("sample.Codec")));
            state.put("injections", injections(context));

            Map<String, String[]> dependencies = new TreeMap<>();
            Map<String, String[]> dependents = new TreeMap<>();
            for (String name : context.getBeanDefinitionNames()) {
                if (!name.startsWith("org.springframework.")) {
                    dependencies.put(name, factory.getDependenciesForBean(name));
                    dependents.put(name, factory.getDependentBeans(name));
                }
            }
            state.put("dependencies", dependencies);
            state.put("dependents", dependents);

            // 先记录产品的可预测类型，再显式取值，防止产品缓存影响测量。
            FactoryBean<?> dynamic = context.getBean("&dynamicFactory", FactoryBean.class);
            state.put("factoryType", dynamic.getClass().getName());
            state.put("advertisedProductType", dynamic.getObjectType());
            state.put("predictedProductType", context.getType("dynamicFactory"));
            state.put(
                    "products",
                    context.getBeanNamesForType(Class.forName("sample.RuntimeProduct"))
            );
            state.put("actualProductType", context.getBean("dynamicFactory").getClass().getName());

            factory.registerSingleton("runtimeOnly", new StringBuilder());
            state.put("runtimeSingleton", context.containsBean("runtimeOnly"));
            state.put("runtimeDefinition", context.containsBeanDefinition("runtimeOnly"));

            // 惰性组件只在这里触发创建，保留其他注入点的观测结果。
            try {
                context.getBean("ambiguousClient");
                state.put("ambiguity", null);
            } catch (BeanCreationException failure) {
                Throwable cause = failure.getMostSpecificCause();
                state.put("ambiguity", cause.getClass().getName());
                if (cause instanceof NoUniqueBeanDefinitionException) {
                    NoUniqueBeanDefinitionException conflict = (NoUniqueBeanDefinitionException) cause;
                    state.put("conflictingNames", conflict.getBeanNamesFound());
                }
            }
            return state;
        }
    }

    /**
     * 分开记录每个参数的实际去向，容器的按名称去重依赖列表不能区分同类型参数。
     *
     * @param context 已刷新的本轮独立上下文
     * @return 源码注入点名称与对应单例名称的映射，未注入时保留空值
     * @throws ReflectiveOperationException 字段缺失或不允许读取时抛出
     * @throws IllegalStateException 注入实例未在当前容器的单例表中找到时抛出
     */
    private static Map<String, String> injections(AnnotationConfigApplicationContext context)
            throws ReflectiveOperationException {
        Map<String, String> results = new LinkedHashMap<>();
        results.put("routeClient.direct", read(context, "routeClient", "constructed"));
        results.put("routeClient.pinned", read(context, "routeClient", "pinned"));
        results.put("routeClient.forced", read(context, "routeClient", "boundBackup"));
        results.put("routeClient.fallback", read(context, "routeClient", "boundDefault"));
        results.put("routeSummary.base", read(context, "routeSummary", "selected"));
        results.put("routeSummary.backup", read(context, "routeSummary", "alternative"));
        results.put("productClient.product", read(context, "productClient", "product"));
        results.put("leftLink.peer", read(context, "leftLink", "peer"));
        results.put("rightLink.peer", read(context, "rightLink", "peer"));
        return results;
    }

    /**
     * 用引用相等比较实际字段与容器持有的单例，不调用候选对象的相等性方法。
     *
     * @param context 持有样本对象的上下文
     * @param bean 待读取的样本组件名
     * @param field 直接注入或保存参数值的包可见字段
     * @return 与字段实例相同的单例名，字段为空时返回空值
     * @throws ReflectiveOperationException 字段缺失或不允许读取时抛出
     * @throws IllegalStateException 非空字段不对应本轮容器中的单例时抛出
     */
    private static String read(
            AnnotationConfigApplicationContext context,
            String bean,
            String field
    ) throws ReflectiveOperationException {
        Object owner = context.getBean(bean);
        Object value = owner.getClass().getDeclaredField(field).get(owner);
        if (value == null) {
            return null;
        }
        ConfigurableListableBeanFactory factory = context.getBeanFactory();
        for (String name : factory.getSingletonNames()) {
            if (factory.getSingleton(name) == value) {
                return name;
            }
        }
        throw new IllegalStateException(bean + "." + field);
    }

    /**
     * 仅注册互相注入的两个组件，观察禁止提前暴露引用时的刷新结果。
     *
     * @return 刷新失败时的根异常类型，刷新成功则返回空值
     * @throws ClassNotFoundException 缺少左端或右端组件类时抛出
     */
    private static String rejectCycle() throws ClassNotFoundException {
        try (AnnotationConfigApplicationContext context = new AnnotationConfigApplicationContext()) {
            context.getDefaultListableBeanFactory().setAllowCircularReferences(false);
            context.register(Class.forName("sample.LeftLink"), Class.forName("sample.RightLink"));
            context.refresh();
            return null;
        } catch (BeanCreationException failure) {
            return failure.getMostSpecificCause().getClass().getName();
        }
    }
}
