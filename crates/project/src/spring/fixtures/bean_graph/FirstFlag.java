package sample;

import org.springframework.stereotype.Component;

/**
 * 在工作树重扫开始前提供旧的组件名，供索引失效测试保留其定位信息。
 *
 * @author refinex
 */
@Component
class FirstFlag {
    /**
     * 由容器创建初始组件，不读取运行环境。
     */
    FirstFlag() {
    }
}
