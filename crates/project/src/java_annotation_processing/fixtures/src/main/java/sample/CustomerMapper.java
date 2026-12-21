package sample;

import org.mapstruct.Mapper;
import org.mapstruct.Mapping;

/**
 * 从 Lombok 生成的访问器读取姓名，由 MapStruct 生成视图构造逻辑。
 *
 * @author refinex
 */
@Mapper
public interface CustomerMapper {
    /**
     * 将客户姓名映射到视图的显示名称。
     *
     * @param customer 客户数据，可以为 {@code null}
     * @return 对应的客户视图，输入为 {@code null} 时返回 {@code null}
     */
    @Mapping(source = "name", target = "displayName")
    CustomerView toView(Customer customer);
}
