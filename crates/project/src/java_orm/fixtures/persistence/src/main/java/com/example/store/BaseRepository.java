package com.example.store;

import org.springframework.data.jpa.repository.JpaRepository;
import org.springframework.data.repository.NoRepositoryBean;

/**
 * 在泛型中间层固定主键类型，领域类型交给下级接口指定。
 *
 * @param <T> 最终持久化类型
 * @author refinex
 */
@NoRepositoryBean
public interface BaseRepository<T> extends JpaRepository<T, Long> {
}
