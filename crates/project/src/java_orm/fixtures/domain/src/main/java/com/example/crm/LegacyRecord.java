package com.example.crm;

/**
 * 只由 Hibernate 映射文件声明为持久对象。
 *
 * @author refinex
 */
public class LegacyRecord {
    /**
     * 旧系统提供的业务主键。
     */
    private Long id;

    /**
     * 原始记录上可供搜索的文本。
     */
    private String label;

    /**
     * 供字段访问模式下的持久化提供程序实例化。
     */
    protected LegacyRecord() {
    }
}
