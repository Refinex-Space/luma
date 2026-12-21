package com.example.crm;

import jakarta.persistence.Entity;
import jakarta.persistence.Id;
import jakarta.persistence.OneToOne;
import jakarta.persistence.Table;

/**
 * 在非拥有端验证账户对客户的一对一回指。
 *
 * @author refinex
 */
@Entity
@Table(name = "accounts")
public class Account {
    /**
     * 账户主键与客户主键相互独立。
     */
    @Id
    private Long id;

    /**
     * 关联列由客户表持有。
     */
    @OneToOne(mappedBy = "account")
    private Customer owner;

    /**
     * 供持久化提供程序创建未初始化的账户。
     */
    protected Account() {
    }
}
