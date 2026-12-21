package sample.reader;

import org.apache.ibatis.annotations.Delete;
import org.apache.ibatis.annotations.Insert;
import org.apache.ibatis.annotations.Select;
import org.apache.ibatis.annotations.Update;
import org.apache.ibatis.session.RowBounds;
import org.springframework.data.domain.Pageable;
import org.springframework.data.jpa.repository.Query;
import org.springframework.data.repository.CrudRepository;
import org.springframework.data.repository.NoRepositoryBean;
import org.springframework.data.repository.RepositoryDefinition;
import org.springframework.data.repository.query.Param;

import java.util.List;

/**
 * 通用接口故意交换领域类型和主键的实参顺序。
 *
 * @param <K> 主键类型
 * @param <T> 实体类型
 * @author refinex
 */
@NoRepositoryBean
public interface Contracts<K, T> extends CrudRepository<T, K> {
    /**
     * 泛型返回类型应从具体子接口还原。
     *
     * @param code 业务编码
     * @return 匹配的库存条目
     */
    T findByCode(@Param("sku") String code);

    /**
     * 验证多层仓库的领域类型解析。
     *
     * @author refinex
     */
    interface Inventory extends Contracts<Long, AccessModel> {
    }

    /**
     * 不继承仓库标记接口时，领域类型来自注解。
     *
     * @author refinex
     */
    @RepositoryDefinition(domainClass = AccessModel.class, idClass = Long.class)
    interface Defined {
        /**
         * 分页参数不参与命名参数绑定。
         *
         * @param code 业务编码
         * @param page 分页条件
         * @return 当前页匹配的库存条目
         */
        @Query("select i from Inventory i where i.code = :sku")
        List<AccessModel> search(@Param("sku") String code, Pageable page);
    }

    /**
     * 未使用 Mapper 标记的接口也能通过 XML 命名空间或方法注解建立联系。
     *
     * @author refinex
     */
    interface Statements {
        /**
         * 未标注语句的重载由 XML 映射侧判断歧义。
         *
         * @param id 主键
         * @return 匹配的库存条目
         */
        AccessModel read(Long id);

        /**
         * 验证分页参数过滤以及语句数组的拼接规则。
         *
         * @param value 待查编码
         * @param bounds 分页范围
         * @return 匹配的库存条目
         */
        @Select({"select * from inventory", "where sku = #{sku}"})
        AccessModel read(
                @org.apache.ibatis.annotations.Param("sku") String value,
                RowBounds bounds
        );

        /**
         * 插入注解仅作为静态文本样例。
         *
         * @param code 业务编码
         */
        @Insert("insert into inventory(sku) values (#{code})")
        void add(String code);

        /**
         * 修改注解仅作为静态文本样例。
         *
         * @param entity 库存条目
         */
        @Update("update inventory set sku = #{code} where item_key = #{id}")
        void revise(AccessModel entity);

        /**
         * 删除注解仅作为静态文本样例。
         *
         * @param id 主键
         */
        @Delete("delete from inventory where item_key = #{id}")
        void remove(Long id);

        /**
         * 默认方法不应被当作抽象映射语句。
         *
         * @return 当前接口声明的版本
         */
        default int version() {
            return 1;
        }
    }
}
