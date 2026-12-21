package sample.reader;

/**
 * 同名业务声明不能被误认作 JPA、Spring Data 或 MyBatis 符号。
 *
 * @author refinex
 */
public interface Namesakes {
    /**
     * 业务自定义的同名标记。
     *
     * @author refinex
     */
    @interface Entity {
    }

    /**
     * 业务自定义的接口标记。
     *
     * @author refinex
     */
    @interface Mapper {
    }

    /**
     * 普通数据对象只能作为 XML 映射候选。
     *
     * @param key 业务标识
     * @param code 业务编码
     * @author refinex
     */
    @Entity
    record Plain(Long key, String code) {
    }

    /**
     * 自定义泛型接口的参数不具备 Spring Data 含义。
     *
     * @param <T> 任意数据类型
     * @param <K> 自定义标识类型
     * @author refinex
     */
    interface JpaRepository<T, K> {
    }

    /**
     * 方法名看似派生查询也不能证明接口身份。
     *
     * @author refinex
     */
    @Mapper
    interface Lookup extends JpaRepository<Plain, Long> {
        /**
         * 只为匹配显式 XML 命名空间保留此方法。
         *
         * @param key 业务标识
         * @return 匹配的数据
         */
        Plain findByKey(Long key);
    }
}
