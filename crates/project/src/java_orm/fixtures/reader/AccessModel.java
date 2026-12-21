package sample.reader;

import jakarta.persistence.Access;
import jakarta.persistence.AccessType;
import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.Id;
import jakarta.persistence.JoinColumn;
import jakarta.persistence.ManyToMany;
import jakarta.persistence.ManyToOne;
import jakarta.persistence.Table;

import java.util.List;

/**
 * 显式字段访问只影响当前类，指定的 getter 仍然优先于同名字段。
 *
 * @author refinex
 */
@Entity(name = "Inventory")
@Table(name = "inventory", schema = "sales", catalog = "warehouse")
@Access(AccessType.FIELD)
public class AccessModel extends GenericBase<Long, AccessModel.Item> {
    /**
     * 当前类应使用读取方法上指定的列名。
     */
    private String code;

    /**
     * 未保存在数据库的对象缓存。
     */
    private transient Object cache;

    /**
     * 无法从通配类型直接确定关联目标，需要读取类字面量。
     */
    @ManyToMany(targetEntity = Item.class)
    private List<?> related;

    /**
     * 供持久层实例化库存条目。
     */
    protected AccessModel() {
    }

    /**
     * 显式覆盖字段访问并提供物理列名。
     *
     * @return 当前条目的业务编码
     */
    @Access(AccessType.PROPERTY)
    @Column(name = "sku")
    public String getCode() {
        return code;
    }

    /**
     * 接收按列名装配的业务编码。
     *
     * @param code 当前条目的编码
     */
    public void setCode(String code) {
        this.code = code;
    }

    /**
     * 验证嵌套声明的限定名和显式连接列。
     *
     * @author refinex
     */
    @Entity
    public static class Item {
        /**
         * 子项标识自行分配。
         */
        @Id
        private Long id;

        /**
         * 反向关联对应父类声明的 children 属性。
         */
        @ManyToOne
        @JoinColumn(name = "parent_id")
        private AccessModel parent;

        /**
         * 供持久层创建子项。
         */
        protected Item() {
        }
    }
}
