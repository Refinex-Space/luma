package sample;

/**
 * 在客户类型和映射接口之外调用两种处理器生成的成员。
 *
 * @author refinex
 */
public final class CustomerService {
    /**
     * 禁止实例化无状态的客户视图入口。
     */
    private CustomerService() {
    }

    /**
     * 根据客户姓名构建列表视图，排除未填写姓名的客户。
     *
     * @param name 客户填写的姓名，可以为 {@code null}
     * @return 客户视图，缺少姓名时返回 {@code null}
     */
    public static CustomerView viewFor(String name) {
        Customer customer = Customer.builder().name(name).build();
        if (customer.getName() == null) {
            return null;
        }

        CustomerMapper mapper = new CustomerMapperImpl();
        return mapper.toView(customer);
    }
}
