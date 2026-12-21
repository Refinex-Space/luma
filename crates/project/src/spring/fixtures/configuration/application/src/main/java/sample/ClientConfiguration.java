package sample;

import org.springframework.beans.factory.annotation.Value;
import org.springframework.boot.context.properties.EnableConfigurationProperties;
import org.springframework.context.annotation.Configuration;
import org.springframework.context.annotation.PropertySource;

/**
 * 在应用模块注册库模块的客户端参数并读取资源文件中的占位符。
 *
 * @author refinex
 */
@Configuration(proxyBeanMethods = false)
@EnableConfigurationProperties(ClientProperties.class)
@PropertySource("classpath:client-defaults.properties")
public class ClientConfiguration {
    /**
     * 与客户端参数中的同名字段比较，检查不同注入路径是否一致。
     */
    @Value("${demo.client.display-name:guest}")
    private String displayName;

    /**
     * 仅在额外属性源中提供的欢迎语，缺失时使用占位符默认值。
     */
    @Value("${demo.client.banner:welcome}")
    private String banner;

    /**
     * 为容器创建配置实例，两个占位符在实例化后注入。
     */
    public ClientConfiguration() {
    }

    /**
     * 读取占位符解析后的客户端名称。
     *
     * @return 当前属性源的名称，未配置时为 {@code guest}
     */
    public String getDisplayName() {
        return displayName;
    }

    /**
     * 读取额外属性源参与解析后的欢迎语。
     *
     * @return 当前属性源的欢迎语，未配置时为 {@code welcome}
     */
    public String getBanner() {
        return banner;
    }
}
