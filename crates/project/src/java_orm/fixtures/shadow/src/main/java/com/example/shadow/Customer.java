package com.example.shadow;

import jakarta.persistence.Entity;
import jakarta.persistence.Id;
import jakarta.persistence.Table;

/**
 * 独立工程中的同名实体，客户仓库不能误选该声明。
 *
 * @author refinex
 */
@Entity(name = "Customer")
@Table(name = "archived_customers")
public class Customer {
    /**
     * 归档客户编号。
     */
    @Id
    private Long id;

    /**
     * 供持久化提供程序还原归档记录。
     */
    protected Customer() {
    }
}
