package sample.invoice;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardOpenOption;
import java.util.Collections;

import org.junit.jupiter.api.Assertions;
import org.junit.jupiter.api.Disabled;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

/**
 * 让三个参数共享同一个展示名称和源码位置，用独立的调用记录核验重跑粒度。
 *
 * @author refinex
 */
public final class InvoiceTest {
    /**
     * JUnit 在每次调用前创建一个没有共享字段的实例。
     */
    public InvoiceTest() {
    }

    /**
     * 记录实际执行的参数与 JDK，第二个参数只在隔离工程提供复验标记后通过。
     *
     * @param amount 本次调用的发票金额
     * @throws IOException 模块的测试输出目录不可写时抛出
     */
    @ParameterizedTest(name = "invoice")
    @ValueSource(ints = {17, 42, 64})
    public void submit(int amount) throws IOException {
        Path target = Paths.get("target");
        String record = amount + "@" + System.getProperty("java.specification.version");
        Files.write(
                target.resolve("luma-invocations.txt"),
                Collections.singletonList(record),
                StandardCharsets.UTF_8,
                StandardOpenOption.CREATE,
                StandardOpenOption.APPEND
        );
        Assertions.assertTrue(
                amount != 42 || Files.exists(target.resolve("luma-accept-42")),
                "review invoice"
        );
    }

    /**
     * 单独选择此方法时应当报告全部跳过，不能生成通过凭据。
     */
    @Test
    @Disabled("No invoice provider")
    public void unavailable() {
        Assertions.fail("Disabled invoice test executed");
    }
}
