package com.example.store;

import com.example.crm.Customer;

import java.util.List;

import org.springframework.data.jpa.repository.Query;
import org.springframework.data.repository.query.Param;

/**
 * 以三种查询语法引用同一客户实体。
 *
 * @author refinex
 */
public interface CustomerRepository extends BaseRepository<Customer> {
    /**
     * 验证组织名称经过嵌套属性访问，并按客户编号倒序。
     *
     * @param login 登录名
     * @param name 主组织名称
     * @return 符合条件的客户
     */
    List<Customer> findByLoginAndOrganization_NameOrderByIdDesc(String login, String name);

    /**
     * 以实体名和属性名执行命名参数查询。
     *
     * @param value 登录名
     * @return 匹配的客户
     */
    @Query("select c from Customer c where c.login = :login")
    List<Customer> byLogin(@Param("login") String value);

    /**
     * 使用实际表与列名描述等价的本地查询。
     *
     * @param value 登录名
     * @return 匹配的客户
     */
    @Query(value = "select * from customers where login_name = :login", nativeQuery = true)
    List<Customer> nativeLogin(@Param("login") String value);
}
