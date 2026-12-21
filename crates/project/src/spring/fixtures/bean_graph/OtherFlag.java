package sample;

import org.springframework.stereotype.Component;

/**
 * 在工作树重扫开始后提供新的组件名，供索引失效测试核对其定位信息。
 *
 * @author refinex
 */
@Component
class OtherFlag {
    /**
     * 由容器创建替换组件，不读取运行环境。
     */
    OtherFlag() {
    }
}
