package com.example.legacy;

import javax.persistence.Access;
import javax.persistence.AccessType;
import javax.persistence.Column;
import javax.persistence.Entity;
import javax.persistence.Id;
import javax.persistence.Table;

/**
 * 用 JPA 2.2 的属性访问模式验证 Java 8 项目的映射来源。
 *
 * @author refinex
 */
@Entity(name = "Book")
@Table(name = "books", schema = "archive")
@Access(AccessType.PROPERTY)
public class LegacyBook {
    /**
     * 旧版持久化模型按访问器读取该值。
     */
    private Long identifier;

    /**
     * 供持久化提供程序还原书目记录。
     */
    protected LegacyBook() {
    }

    /**
     * 读取存档表中的业务主键。
     *
     * @return 书目编号，未分配时为 {@code null}
     */
    @Id
    @Column(name = "book_id")
    public Long getIdentifier() {
        return identifier;
    }

    /**
     * 还原存档记录时写入原编号。
     *
     * @param identifier 存档表中的书目编号
     */
    protected void setIdentifier(Long identifier) {
        this.identifier = identifier;
    }
}
