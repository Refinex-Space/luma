package sample;

import java.util.List;

import org.springframework.boot.context.properties.ConfigurationProperties;

/**
 * 供应用模块绑定的客户端参数，使用 JavaBean 访问器支持 JDK 8。
 *
 * @author refinex
 */
@ConfigurationProperties(prefix = "demo.client")
public class ClientProperties {
    /**
     * 显示名称，用于比较宽松绑定与占位符注入。
     */
    private String displayName;

    /**
     * 发生临时错误时的重试次数，未配置时保留三次。
     */
    private int retryCount = 3;

    /**
     * 传输参数由绑定器直接写入已存在的嵌套对象。
     */
    private final Transport transport = new Transport();

    /**
     * 按配置顺序排列的节点，优先级更高的列表会替换整个旧列表。
     */
    private List<String> hosts;

    /**
     * 为一次配置绑定创建独立的传输参数并保留默认重试次数。
     */
    public ClientProperties() {
    }

    /**
     * 读取来自当前属性源的显示名称。
     *
     * @return 已绑定的名称，未配置时为 {@code null}
     */
    public String getDisplayName() {
        return displayName;
    }

    /**
     * 接收绑定器根据宽松名称找到的值。
     *
     * @param displayName 当前生效的客户端名称
     */
    public void setDisplayName(String displayName) {
        this.displayName = displayName;
    }

    /**
     * 读取初次请求失败后允许的重试次数。
     *
     * @return 绑定结果或类中声明的默认次数
     */
    public int getRetryCount() {
        return retryCount;
    }

    /**
     * 用整数转换后的结果覆盖默认次数。
     *
     * @param retryCount 初次请求失败后允许的重试次数
     */
    public void setRetryCount(int retryCount) {
        this.retryCount = retryCount;
    }

    /**
     * 为嵌套配置提供稳定的绑定目标。
     *
     * @return 此客户端独有的传输参数
     */
    public Transport getTransport() {
        return transport;
    }

    /**
     * 读取绑定后的整个节点列表。
     *
     * @return 当前来源提供的有序节点，未配置时为 {@code null}
     */
    public List<String> getHosts() {
        return hosts;
    }

    /**
     * 接收配置绑定器已选定的完整列表。
     *
     * @param hosts 当前生效的有序节点
     */
    public void setHosts(List<String> hosts) {
        this.hosts = hosts;
    }

    /**
     * 将客户端目的端口与应用自身的监听端口区分开。
     *
     * @author refinex
     */
    public static class Transport {
        /**
         * 模拟目标的端口号，仅用于读取配置，不建立连接。
         */
        private int port;

        /**
         * 允许绑定器按 JavaBean 约定逐项填充嵌套配置。
         */
        public Transport() {
        }

        /**
         * 读取客户端连接目标的端口号。
         *
         * @return 嵌套属性绑定的端口号，未配置时为零
         */
        public int getPort() {
            return port;
        }

        /**
         * 接收嵌套路径对应的整数。
         *
         * @param port 模拟目标的端口号
         */
        public void setPort(int port) {
            this.port = port;
        }
    }
}
