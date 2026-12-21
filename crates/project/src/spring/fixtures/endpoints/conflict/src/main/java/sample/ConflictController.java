package sample;

import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RestController;

/**
 * 仅在负例上下文注册，与普通报表下载使用完全相同的映射条件。
 *
 * @author refinex
 */
@RestController
public final class ConflictController {
    /**
     * 创建无需外部依赖的重复映射样本。
     */
    public ConflictController() {
    }

    /**
     * 用完整路径与另一控制器分层声明的同一路径产生冲突。
     *
     * @return 正常情况下不会被调用的响应
     */
    @GetMapping("/reports/download")
    public String duplicate() {
        return "duplicate";
    }
}
