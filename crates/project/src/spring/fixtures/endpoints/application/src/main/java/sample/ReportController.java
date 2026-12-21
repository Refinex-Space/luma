package sample;

import org.springframework.stereotype.Controller;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.ResponseBody;

/**
 * 在普通控制器中并列声明响应体和视图名，区分同一路径下的请求条件。
 *
 * @author refinex
 */
@Controller
@RequestMapping("/reports")
public final class ReportController {
    /**
     * 创建无需报表服务的控制器样本。
     */
    public ReportController() {
    }

    /**
     * 提供没有额外筛选条件的报表下载。
     *
     * @return 默认报表内容
     */
    @ResponseBody
    @GetMapping("/download")
    public String download() {
        return "default";
    }

    /**
     * 通过额外的合作方请求头区分下载映射。
     *
     * @return 合作方报表内容
     */
    @ResponseBody
    @GetMapping(path = "/download", headers = "X-Partner")
    public String partnerDownload() {
        return "partner";
    }

    /**
     * 通过指定的响应媒体类型区分下载映射。
     *
     * @return XML 格式的报表样本
     */
    @ResponseBody
    @GetMapping(path = "/download", produces = "application/xml")
    public String xmlDownload() {
        return "<report/>";
    }

    /**
     * 接收逗号分隔的报表内容。
     *
     * @param report CSV 格式的请求体
     * @return 接收到的报表内容
     */
    @ResponseBody
    @PostMapping(path = "/upload", consumes = "text/csv")
    public String uploadCsv(@RequestBody String report) {
        return report;
    }

    /**
     * 在相同地址接收另一种媒体类型的报表内容。
     *
     * @param report XML 格式的请求体
     * @return 接收到的报表内容
     */
    @ResponseBody
    @PostMapping(path = "/upload", consumes = "application/xml")
    public String uploadXml(@RequestBody String report) {
        return report;
    }

    /**
     * 为未限制 HTTP 方法的页面映射提供视图名。
     *
     * @return 由视图解析器处理的逻辑名称
     */
    @RequestMapping("/home")
    public String home() {
        return "reports";
    }
}
