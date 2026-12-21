package sample;

import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestMethod;

/**
 * 在独立模块声明商品历史查询契约，供实现类继承方法和参数映射。
 *
 * @author refinex
 */
public interface ItemApi {
    /**
     * 用相同的相对路径读取历史记录，或仅请求响应头。
     *
     * @param itemId 路径变量 {@code id} 对应的商品标识
     * @return 用于区分商品的样本内容
     */
    @RequestMapping(path = "/history/{id}", method = {RequestMethod.GET, RequestMethod.HEAD})
    String history(@PathVariable("id") String itemId);
}
