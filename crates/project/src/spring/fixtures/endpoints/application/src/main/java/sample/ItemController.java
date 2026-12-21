package sample;

import org.springframework.web.bind.annotation.DeleteMapping;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PatchMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.PutMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.RestController;

/**
 * 在两个版本路径下暴露同一组商品操作，所有静态映射均要求租户请求头。
 *
 * @author refinex
 */
@RestController
@RequestMapping(path = {"/api/items", "/v2/items"}, headers = "X-Tenant", produces = "application/json")
public final class ItemController implements ItemApi {
    /**
     * 创建不访问持久层的商品映射样本。
     */
    public ItemController() {
    }

    /**
     * 按完整视图读取商品，两种地址都要求预览请求头。
     *
     * @param itemId 路径中的商品标识
     * @param view 必须为 {@code full} 的视图参数
     * @return 商品标识与视图选择
     */
    @GetMapping(path = {"/{id}", "/{id}/summary"}, params = "view=full", headers = "X-Mode=preview")
    public String details(@PathVariable("id") String itemId, @RequestParam("view") String view) {
        return itemId + view;
    }

    /**
     * 在与完整视图相同的地址上按查询参数选择精简视图。
     *
     * @param itemId 路径中的商品标识
     * @param view 必须为 {@code compact} 的视图参数
     * @return 商品标识与视图选择
     */
    @GetMapping(path = {"/{id}", "/{id}/summary"}, params = "view=compact", headers = "X-Mode=preview")
    public String compact(@PathVariable("id") String itemId, @RequestParam("view") String view) {
        return itemId + view;
    }

    /**
     * 使用方法级响应类型将 JSON 请求作为纯文本回显。
     *
     * @param payload 商品的完整 JSON 表示
     * @return 未经修改的请求内容
     */
    @PostMapping(consumes = "application/json", produces = "text/plain")
    public String create(@RequestBody String payload) {
        return payload;
    }

    /**
     * 为已有商品接收完整的替换内容。
     *
     * @param itemId 路径中的商品标识
     * @param payload 替换后的完整 JSON 表示
     * @return 用于核对请求内容的样本
     */
    @PutMapping(value = "/{id}", consumes = "application/json")
    public String replace(@PathVariable("id") String itemId, @RequestBody String payload) {
        return payload;
    }

    /**
     * 为指定商品接收局部更新。
     *
     * @param itemId 路径中的商品标识
     * @param patch JSON 合并补丁
     * @return 用于核对补丁内容的样本
     */
    @PatchMapping(path = "/{id}", consumes = "application/merge-patch+json")
    public String update(@PathVariable("id") String itemId, @RequestBody String patch) {
        return patch;
    }

    /**
     * 标出删除请求的目标，不执行实际删除。
     *
     * @param itemId 路径中的商品标识
     * @return 请求指向的商品标识
     */
    @DeleteMapping("/{id}")
    public String remove(@PathVariable("id") String itemId) {
        return itemId;
    }

    /**
     * 使用库模块的组合注解查找商品。
     *
     * @param query 可省略的查询词，未提供时为 {@code null}
     * @return 查询词，缺省时返回空字符串
     */
    @Lookup(route = "/lookup")
    public String lookup(@RequestParam(name = "q", required = false) String query) {
        return query == null ? "" : query;
    }

    /**
     * {@inheritDoc}
     */
    @Override
    public String history(String itemId) {
        return itemId;
    }

    /**
     * 提供一个只允许通过显式运行时注册暴露的方法。
     *
     * @return 用于区分运行时映射的固定值
     */
    public String dynamic() {
        return "runtime";
    }
}
