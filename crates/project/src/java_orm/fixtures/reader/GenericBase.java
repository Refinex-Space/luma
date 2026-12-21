package sample.reader;

import jakarta.persistence.Column;
import jakarta.persistence.GeneratedValue;
import jakarta.persistence.Id;
import jakarta.persistence.MappedSuperclass;
import jakarta.persistence.OneToMany;
import jakarta.persistence.Transient;

import java.util.Map;

/**
 * 子类在另一文件中绑定主键和关联类型，访问策略由主键 getter 推断。
 *
 * @param <K> 主键类型
 * @param <T> 子项类型
 * @author refinex
 */
@MappedSuperclass
public abstract class GenericBase<K, T> {
    /**
     * 对外属性名称与存储字段名称刻意不同。
     */
    private K key;

    /**
     * 关联应指向映射值类型，而非字符串键。
     */
    private Map<String, T> indexed;

    /**
     * 供实体子类按默认构造协议初始化。
     */
    protected GenericBase() {
    }

    /**
     * 验证未显式指定策略时的默认主键生成方式。
     *
     * @return 持久化分配的主键，尚未保存时可以为空
     */
    @Id
    @GeneratedValue
    @Column(name = "item_key")
    public K getId() {
        return key;
    }

    /**
     * 接收持久层回填的标识。
     *
     * @param key 持久层分配的主键
     */
    public void setId(K key) {
        this.key = key;
    }

    /**
     * 子项按主表关联反向归组。
     *
     * @return 按业务键组织的子项集合
     */
    @OneToMany(mappedBy = "parent")
    public Map<String, T> getChildren() {
        return indexed;
    }

    /**
     * 替换当前父项的全部子项。
     *
     * @param children 按业务键组织的子项集合
     */
    public void setChildren(Map<String, T> children) {
        indexed = children;
    }

    /**
     * 计算属性应从映射结果中移除。
     *
     * @return 是否已分配主键
     */
    @Transient
    public boolean isStored() {
        return key != null;
    }
}
