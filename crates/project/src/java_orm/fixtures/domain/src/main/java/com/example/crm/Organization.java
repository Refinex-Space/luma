package com.example.crm;

import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.Id;
import jakarta.persistence.OneToMany;
import jakarta.persistence.Table;

import java.util.List;

/**
 * 展示集合元素的真实类型与派生属性路径。
 *
 * @author refinex
 */
@Entity
@Table(name = "organizations")
public class Organization {
    /**
     * 组织的稳定标识。
     */
    @Id
    private Long id;

    /**
     * 供跨实体派生查询匹配的属性。
     */
    @Column(name = "org_name")
    private String name;

    /**
     * 外键位于客户表，集合本身没有同名列。
     */
    @OneToMany(mappedBy = "organization")
    private List<Customer> customers;

    /**
     * 供持久化提供程序实例化。
     */
    protected Organization() {
    }
}
