package sample;

import org.junit.Test;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNull;

/**
 * 核实生成的构建器、访问器和映射实现能够一起运行。
 *
 * @author refinex
 */
public final class CustomerServiceTest {
    /**
     * 为每个用例提供 JUnit 4 所需的公共无参构造器。
     */
    public CustomerServiceTest() {
    }

    /**
     * 比较整个视图，确保映射器读取了姓名并填入不同名的属性。
     */
    @Test
    public void mapsCustomerNameToDisplayName() {
        assertEquals(new CustomerView("Ada"), CustomerService.viewFor("Ada"));
    }

    /**
     * 姓名缺失时应在调用映射器之前跳过该客户。
     */
    @Test
    public void skipsUnnamedCustomer() {
        assertNull(CustomerService.viewFor(null));
    }

    /**
     * 映射器自身也要处理没有客户对象的情况。
     */
    @Test
    public void skipsMissingCustomer() {
        assertNull(new CustomerMapperImpl().toView(null));
    }
}
