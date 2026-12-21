package com.example.store;

import com.example.crm.Account;
import org.springframework.data.repository.CrudRepository;

/**
 * 验证直接继承基础仓库时可以解析账户类型。
 *
 * @author refinex
 */
public interface AccountRepository extends CrudRepository<Account, Long> {
}
