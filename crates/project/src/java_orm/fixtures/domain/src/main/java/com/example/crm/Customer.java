package com.example.crm;

import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.GeneratedValue;
import jakarta.persistence.GenerationType;
import jakarta.persistence.Id;
import jakarta.persistence.JoinColumn;
import jakarta.persistence.ManyToMany;
import jakarta.persistence.ManyToOne;
import jakarta.persistence.OneToOne;
import jakarta.persistence.Table;
import jakarta.persistence.Transient;

import java.util.Set;

/**
 * 同时提供列映射、三个关系拥有端和非持久属性。
 *
 * @author refinex
 */
@Entity(name = "Customer")
@Table(name = "customers")
public class Customer {
    /**
     * 在插入记录时由数据库分配编号。
     */
    @Id
    @GeneratedValue(strategy = GenerationType.IDENTITY)
    @Column(name = "customer_id")
    private Long id;

    /**
     * 查询使用此属性名，SQL 使用其列名。
     */
    @Column(name = "login_name")
    private String login;

    /**
     * 客户所属的主组织，供派生查询遍历。
     */
    @ManyToOne
    @JoinColumn(name = "organization_id")
    private Organization organization;

    /**
     * 外键在客户表上，账户通过 mappedBy 反向访问。
     */
    @OneToOne
    @JoinColumn(name = "account_id")
    private Account account;

    /**
     * 除主组织外可加入多个组织。
     */
    @ManyToMany
    private Set<Organization> memberships;

    /**
     * 界面临时值，不对应持久化列。
     */
    @Transient
    private String display;

    /**
     * 供持久化提供程序实例化。
     */
    protected Customer() {
    }
}
