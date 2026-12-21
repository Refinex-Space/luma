package sample;

import lombok.Builder;
import lombok.Getter;

/**
 * 提供只读的客户数据，供调用方和映射器共同使用 Lombok 生成的访问器。
 *
 * @author refinex
 */
@Getter
public final class Customer {
    /**
     * 客户填写的姓名，未填写时为 {@code null}。
     */
    private final String name;

    /**
     * 由构建器保存原始姓名，是否展示由调用方决定。
     *
     * @param name 客户输入的姓名，可以为 {@code null}
     */
    @Builder
    private Customer(String name) {
        this.name = name;
    }
}
