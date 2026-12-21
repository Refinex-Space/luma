package probe;

import com.fasterxml.jackson.databind.ObjectMapper;
import org.springframework.boot.SpringApplication;
import org.springframework.boot.SpringBootVersion;
import org.springframework.boot.context.config.ConfigDataEnvironmentPostProcessor;
import org.springframework.boot.context.properties.bind.BindException;
import org.springframework.boot.context.properties.bind.BindHandler;
import org.springframework.boot.context.properties.bind.Bindable;
import org.springframework.boot.context.properties.bind.Binder;
import org.springframework.boot.context.properties.bind.UnboundConfigurationPropertiesException;
import org.springframework.boot.context.properties.bind.handler.NoUnboundElementsBindHandler;
import org.springframework.boot.context.properties.source.ConfigurationProperty;
import org.springframework.boot.context.properties.source.ConfigurationPropertyName;
import org.springframework.boot.context.properties.source.ConfigurationPropertySource;
import org.springframework.boot.context.properties.source.ConfigurationPropertySources;
import org.springframework.boot.env.SystemEnvironmentPropertySourceEnvironmentPostProcessor;
import org.springframework.boot.origin.Origin;
import org.springframework.boot.origin.TextResourceOrigin;
import org.springframework.context.annotation.AnnotatedBeanDefinitionReader;
import org.springframework.context.support.GenericApplicationContext;
import org.springframework.core.SpringVersion;
import org.springframework.core.env.MapPropertySource;
import org.springframework.core.env.MutablePropertySources;
import org.springframework.core.env.PropertySource;
import org.springframework.core.env.SimpleCommandLinePropertySource;
import org.springframework.core.env.StandardEnvironment;
import org.springframework.core.env.SystemEnvironmentPropertySource;
import sample.ClientConfiguration;
import sample.ClientProperties;

import java.io.IOException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * 对照配置文件加载、逐键查询、宽松绑定和容器注入，仅注册两个样例模块的类型。
 *
 * @author refinex
 */
public final class ConfigurationProbe {
    /**
     * 仅导出样例声明的非敏感键，额外保留列表第二项以比较单键查询与整表替换。
     */
    private static final List<String> KEYS = Arrays.asList(
            "demo.client.display-name",
            "demo.client.retry-count",
            "demo.client.transport.port",
            "demo.client.hosts[0]",
            "demo.client.hosts[1]",
            "demo.client.banner",
            "demo.client.legacy-name",
            "spring.application.name",
            "server.port",
            "server.use-forward-headers"
    );

    /**
     * 仅允许固定的静态入口启动本地对照。
     */
    private ConfigurationProbe() {
    }

    /**
     * 在 Spring 创建默认属性源之前隔离宿主环境，避免绑定结果受执行机器影响。
     *
     * @author refinex
     */
    private static final class IsolatedEnvironment extends StandardEnvironment {
        /**
         * 保留标准属性源的名称及顺序，使每次观察都能单独替换模拟值。
         */
        private IsolatedEnvironment() {
        }

        /**
         * 阻止容器在初始化和注册环境单例时读取宿主变量。
         *
         * @return 不含任何真实环境变量的空映射
         */
        @Override
        public Map<String, Object> getSystemEnvironment() {
            return Collections.emptyMap();
        }

        /**
         * 保证容器不会从宿主 JVM 参数中获取业务配置。
         *
         * @return 不含任何真实系统属性的空映射
         */
        @Override
        public Map<String, Object> getSystemProperties() {
            return Collections.emptyMap();
        }
    }

    /**
     * 分别在独立环境中运行正例和对照组，将可复核结果写至标准输出。
     *
     * @param args 忽略所有外部参数，输入仅取自夹具
     * @throws IOException 结果无法序列化或写入标准输出时抛出
     */
    public static void main(String[] args) throws IOException {
        Map<String, Object> result = new LinkedHashMap<>();
        result.put("boot", SpringBootVersion.getVersion());
        result.put("framework", SpringVersion.getVersion());
        result.put(
                "cases", Arrays.asList(
                        observe("default", new IsolatedEnvironment()),
                        observe("dev", new IsolatedEnvironment(), "dev"),
                        observe("prod", new IsolatedEnvironment(), "prod"),
                        observe("dev-prod", new IsolatedEnvironment(), "dev", "prod"),
                        observe("prod-dev", new IsolatedEnvironment(), "prod", "dev"),
                        observe("blue", new IsolatedEnvironment(), "blue"),
                        observe("environment", simulated(), "dev", "prod"),
                        observe("system", withSystemProperty(), "dev", "prod"),
                        observe("command-line", withArguments(), "dev", "prod")
                )
        );
        Map<String, Object> controls = new LinkedHashMap<>();
        for (String file : Arrays.asList(
                "duplicate/application.properties",
                "duplicate/application.yaml",
                "malformed/application.yml",
                "malformed/application.properties",
                "invalid/application.properties",
                "unknown/application.properties"
        )) {
            controls.put(file, control(file));
        }
        result.put("controls", controls);
        new ObjectMapper().writeValue(System.out, result);
    }

    /**
     * 模拟环境变量的大小写、连字符省略和列表下标映射。
     *
     * @return 保持 Spring 标准属性源名称及顺序的环境
     */
    private static IsolatedEnvironment simulated() {
        IsolatedEnvironment environment = new IsolatedEnvironment();
        Map<String, Object> variables = new LinkedHashMap<>();
        variables.put("DEMO_CLIENT_DISPLAYNAME", "from-environment");
        variables.put("DEMO_CLIENT_HOSTS_0_", "env-a");
        variables.put("DEMO_CLIENT_RETRYCOUNT", "12");
        variables.put("SERVER_PORT", "8500");
        String name = StandardEnvironment.SYSTEM_ENVIRONMENT_PROPERTY_SOURCE_NAME;
        environment.getPropertySources()
                .replace(name, new SystemEnvironmentPropertySource(name, variables));
        return environment;
    }

    /**
     * 在标准系统属性位置放入一个与模拟环境变量竞争的值。
     *
     * @return 同时包含两类模拟系统来源的环境
     */
    private static IsolatedEnvironment withSystemProperty() {
        IsolatedEnvironment environment = simulated();
        String name = StandardEnvironment.SYSTEM_PROPERTIES_PROPERTY_SOURCE_NAME;
        Map<String, Object> values = Collections.singletonMap("server.port", "8600");
        environment.getPropertySources().replace(name, new MapPropertySource(name, values));
        return environment;
    }

    /**
     * 用 Spring 命令行解析器构建固定参数，避免将探针的实际启动参数传给样例。
     *
     * @return 以命令行属性为最高优先级的模拟环境
     */
    private static IsolatedEnvironment withArguments() {
        IsolatedEnvironment environment = withSystemProperty();
        environment.getPropertySources()
                .addFirst(new SimpleCommandLinePropertySource("--server.port=8700"));
        return environment;
    }

    /**
     * 在添加配置类之前调用 Boot 的配置加载器，保留每个文档的来源和优先级。
     *
     * @param environment 本轮独有的标准属性源集合
     * @param location 受控类路径目录或单份对照文件
     * @param profiles 按激活顺序排列的 Spring 配置组
     * @throws RuntimeException 配置资源缺失或其中的文档无法解析时抛出
     */
    private static void load(IsolatedEnvironment environment, String location, String... profiles) {
        environment.setActiveProfiles(profiles);
        MutablePropertySources sources = environment.getPropertySources();
        sources.addLast(new MapPropertySource(
                "fixture",
                Collections.singletonMap("spring.config.location", location)
        ));
        // 处理器只读取环境变量前缀。不要调用 SpringApplication.run 触发应用自动配置。
        new SystemEnvironmentPropertySourceEnvironmentPostProcessor().postProcessEnvironment(
                environment, new SpringApplication(ClientConfiguration.class)
        );
        ConfigurationPropertySources.attach(environment);
        ConfigDataEnvironmentPostProcessor.applyTo(environment);
    }

    /**
     * 在同一环境中比较显式绑定、注册的配置 Bean、占位符与逐键查询。
     *
     * @param id 在对照记录中区分不同输入的稳定标识
     * @param environment 已准备好模拟系统来源的隔离环境
     * @param profiles 本次激活的 Spring 配置组
     * @return 实际生效的配置、各绑定路径的结果与每个键的全部候选来源
     * @throws RuntimeException 正例无法加载、容器初始化失败或绑定失败时抛出
     */
    private static Map<String, Object> observe(
            String id, IsolatedEnvironment environment, String... profiles
    ) {
        load(environment, "classpath:/", profiles);
        try (GenericApplicationContext context = new GenericApplicationContext()) {
            context.setEnvironment(environment);
            new AnnotatedBeanDefinitionReader(context).register(ClientConfiguration.class);
            context.refresh();
            Map<String, Object> result = new LinkedHashMap<>();
            result.put("id", id);
            result.put("profiles", environment.getActiveProfiles());
            PropertySource<?> variables = environment.getPropertySources()
                    .get(StandardEnvironment.SYSTEM_ENVIRONMENT_PROPERTY_SOURCE_NAME);
            result.put("variables", variables.getSource());
            Binder binder = Binder.get(environment);
            Map<String, Object> bound = values(binder.bind("demo.client", ClientProperties.class)
                    .get());
            bound.put("server.port", binder.bind("server.port", Integer.class).get());
            bound.put(
                    "spring.application.name",
                    binder.bind("spring.application.name", String.class).get()
            );
            result.put("bound", bound);
            result.put("bean", values(context.getBean(ClientProperties.class)));
            ClientConfiguration configuration = context.getBean(ClientConfiguration.class);
            Map<String, String> injected = new LinkedHashMap<>();
            injected.put("demo.client.display-name", configuration.getDisplayName());
            injected.put("demo.client.banner", configuration.getBanner());
            result.put("injected", injected);
            Map<String, String> resolved = new LinkedHashMap<>();
            Map<String, Object> sources = new LinkedHashMap<>();
            for (String key : KEYS) {
                resolved.put(key, environment.getProperty(key));
                sources.put(key, origins(environment, key));
            }
            result.put("environment", resolved);
            result.put("origins", sources);
            return result;
        }
    }

    /**
     * 将 JavaBean 展开为规范键，保留整数、列表和未配置的空值。
     *
     * @param properties 独立绑定或容器注入生成的客户端参数
     * @return 同一套键名下可逐项比较的绑定值
     */
    private static Map<String, Object> values(ClientProperties properties) {
        Map<String, Object> values = new LinkedHashMap<>();
        values.put("demo.client.display-name", properties.getDisplayName());
        values.put("demo.client.retry-count", properties.getRetryCount());
        values.put("demo.client.transport.port", properties.getTransport().getPort());
        values.put("demo.client.hosts", properties.getHosts());
        return values;
    }

    /**
     * 沿 Boot 提供的实际查找顺序保留匹配项。文本位置转换为从一开始的行列号。
     *
     * @param environment 已完成配置加载和额外属性源注册的环境
     * @param key 样例允许导出的规范属性名
     * @return 从最高优先级开始的候选属性列表，未提供该键时为空
     */
    private static List<Map<String, Object>> origins(IsolatedEnvironment environment, String key) {
        ConfigurationPropertyName name = ConfigurationPropertyName.of(key);
        List<Map<String, Object>> origins = new ArrayList<>();
        for (ConfigurationPropertySource source : ConfigurationPropertySources.get(environment)) {
            ConfigurationProperty property = source.getConfigurationProperty(name);
            if (property == null) {
                continue;
            }
            PropertySource<?> underlying = (PropertySource<?>) source.getUnderlyingSource();
            Map<String, Object> candidate = new LinkedHashMap<>();
            candidate.put("source", underlying.getName());
            candidate.put("origin", String.valueOf(property.getOrigin()));
            candidate.put("value", property.getValue());
            Origin origin = property.getOrigin();
            if (origin instanceof TextResourceOrigin) {
                TextResourceOrigin text = (TextResourceOrigin) origin;
                candidate.put("file", text.getResource().getFilename());
                candidate.put("line", text.getLocation().getLine() + 1);
                candidate.put("column", text.getLocation().getColumn() + 1);
            }
            origins.add(candidate);
        }
        return origins;
    }

    /**
     * 将对照文件逐份交给配置加载器与绑定器，区分语法错误、转换失败和未知属性。
     *
     * @param file 相对对照目录的单份输入文件
     * @return 正常绑定值或异常类型与失败阶段，不记录异常消息或宿主路径
     */
    private static Map<String, Object> control(String file) {
        IsolatedEnvironment environment = new IsolatedEnvironment();
        Map<String, Object> result = new LinkedHashMap<>();
        String stage = "config-data";
        try {
            load(environment, "classpath:/controls/" + file);
            stage = "binder";
            Binder binder = Binder.get(environment);
            ClientProperties client = binder.bind("demo.client", ClientProperties.class).get();
            result.put("bound", values(client));
            result.put("origins", origins(environment, "demo.client.display-name"));
            stage = "strict-binder";
            binder.bind(
                    "demo.client",
                    Bindable.of(ClientProperties.class),
                    new NoUnboundElementsBindHandler(BindHandler.DEFAULT)
            );
            result.put("stage", "success");
        } catch (RuntimeException exception) {
            result.put("stage", stage);
            result.put("exception", exception.getClass().getName());
            if (exception instanceof BindException) {
                result.put("key", ((BindException) exception).getName().toString());
            }
            Throwable cause = exception;
            while (cause.getCause() != null) {
                cause = cause.getCause();
            }
            result.put("cause", cause.getClass().getName());
            if (cause instanceof UnboundConfigurationPropertiesException) {
                List<String> unknown = new ArrayList<>();
                UnboundConfigurationPropertiesException failure =
                        (UnboundConfigurationPropertiesException) cause;
                for (ConfigurationProperty item : failure.getUnboundProperties()) {
                    unknown.add(item.getName().toString());
                }
                result.put("unbound", unknown);
            }
        }
        return result;
    }
}
