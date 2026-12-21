package com.example.crm;

import org.apache.ibatis.annotations.Mapper;
import org.apache.ibatis.annotations.Param;

/**
 * 在领域模块公开查询契约，语句由消费模块提供。
 *
 * @author refinex
 */
@Mapper
public interface CustomerMapper {
    /**
     * 按稳定编号查询客户，供跨模块结果映射验证。
     *
     * @param id 客户编号，与 XML 参数 customerId 绑定
     * @return 匹配的客户，无记录时为 {@code null}
     */
    Customer findOne(@Param("customerId") Long id);
}
