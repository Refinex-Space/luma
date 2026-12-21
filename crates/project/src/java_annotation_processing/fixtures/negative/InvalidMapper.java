package sample;

import org.mapstruct.Mapper;
import org.mapstruct.Mapping;

/**
 * 仅在失败用例中加入编译，检查映射错误是否指向这个接口的注解。
 *
 * @author refinex
 */
@Mapper
public interface InvalidMapper {
    /**
     * 引用不存在的源属性，触发 MapStruct 的属性校验。
     *
     * @param customer 只有姓名属性的客户数据
     * @return 因源属性错误而无法生成的客户视图
     */
    @Mapping(source = "missingName", target = "displayName")
    CustomerView toView(Customer customer);
}
