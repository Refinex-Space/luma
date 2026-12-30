package dev.luma.junit;

import java.io.BufferedWriter;
import java.io.IOException;
import java.io.InputStream;
import java.net.URISyntaxException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardOpenOption;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Base64;
import java.util.HashMap;
import java.util.Map;
import java.util.UUID;

import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.support.descriptor.MethodSource;
import org.junit.platform.launcher.Launcher;
import org.junit.platform.launcher.TestExecutionListener;
import org.junit.platform.launcher.TestIdentifier;
import org.junit.platform.launcher.TestPlan;

/**
 * 仅为本轮测试保留平台节点、方法位置和执行结果，不采集参数值、异常正文或标准输出。
 * 并行执行回调共享同一计划，文件缺少结束记录时由 IDE 拒绝精确重跑。
 *
 * @author refinex
 */
public final class LumaTestListener implements TestExecutionListener {
    /**
     * 同一计划中已进入执行阶段的叶节点和单调时钟起点。
     */
    private final Map<String, Long> started = new HashMap<>();

    /**
     * 仅写入当前类所在的私有临时目录，普通 Maven 运行不能因辅助记录失败而改变结果。
     */
    private BufferedWriter writer;

    /**
     * 已经完成或明确跳过的叶节点数量，用于校验完整性。
     */
    private int count;

    /**
     * 容器失败、无方法来源或写入不完整时阻止产生有效的结束记录。
     */
    private boolean incomplete;

    /**
     * 供 JUnit 平台的服务加载器和独立节点启动器创建本轮监听器。
     */
    public LumaTestListener() {
    }

    /**
     * 标识当前提供程序实际加载的平台启动器，避免重跑时使用另一个同版本归档。
     *
     * @return 运行时启动器文件的 SHA-256 摘要，不包含本机路径
     * @throws IOException 启动器不是可读取的受限大小归档时抛出
     * @throws URISyntaxException 运行时未提供有效的归档位置时抛出
     * @throws NoSuchAlgorithmException 当前 JDK 不支持 SHA-256 时抛出
     */
    private static String launcherDigest()
            throws IOException, URISyntaxException, NoSuchAlgorithmException {
        Path file = Paths.get(Launcher.class.getProtectionDomain()
                .getCodeSource()
                .getLocation()
                .toURI());
        if (!Files.isRegularFile(file) || Files.size(file) > 8 * 1024 * 1024) {
            throw new IOException("Unsupported JUnit launcher");
        }
        MessageDigest digest = MessageDigest.getInstance("SHA-256");
        try (InputStream input = Files.newInputStream(file)) {
            byte[] buffer = new byte[8192];
            int length;
            while ((length = input.read(buffer)) != -1) {
                digest.update(buffer, 0, length);
            }
        }
        return Base64.getEncoder().encodeToString(digest.digest());
    }

    /**
     * 各次发现和执行分别建档，防止同一进程里的多个测试计划覆盖彼此。
     *
     * @param plan 本次实际开始执行的测试计划
     */
    @Override
    public synchronized void testPlanExecutionStarted(TestPlan plan) {
        started.clear();
        count = 0;
        incomplete = false;
        try {
            Path directory = Paths.get(LumaTestListener.class.getProtectionDomain().getCodeSource()
                    .getLocation().toURI());
            String digest = launcherDigest();
            String version = Launcher.class.getPackage().getImplementationVersion();
            String jdk = System.getProperty("java.specification.version");
            Path output = directory.resolve("plan-" + UUID.randomUUID() + ".tsv");
            writer = Files.newBufferedWriter(
                    output, StandardCharsets.UTF_8,
                    StandardOpenOption.CREATE_NEW, StandardOpenOption.WRITE
            );
            writer.write("LUMA-JUNIT-2\t" + version + "\t" + jdk + "\t" + digest + "\n");
        } catch (IOException | URISyntaxException | NoSuchAlgorithmException |
                 RuntimeException exception) {
            incomplete = true;
        }
    }

    /**
     * 区分叶节点和容器，记录开始时间以核对每条完成回调。
     *
     * @param test 当前开始运行的节点
     */
    @Override
    public synchronized void executionStarted(TestIdentifier test) {
        if (test.isTest() && started.put(test.getUniqueId(), System.nanoTime()) != null) {
            incomplete = true;
        }
    }

    /**
     * 记录禁用的叶节点，跳过的容器缺少逐项运行证据。
     *
     * @param test 没有进入执行阶段的节点
     * @param reason 平台提供的跳过原因，可能含有用户信息，不写入记录
     */
    @Override
    public synchronized void executionSkipped(TestIdentifier test, String reason) {
        if (test.isTest()) {
            record(test, "skipped", 0, null);
        } else {
            incomplete = true;
        }
    }

    /**
     * 归并通过、失败和中止结果。容器初始化或收尾失败时不将局部成功视作整轮成功。
     *
     * @param test 完成的测试或容器
     * @param result 当前节点的终态和可选异常
     */
    @Override
    public synchronized void executionFinished(TestIdentifier test, TestExecutionResult result) {
        if (!test.isTest()) {
            if (result.getStatus() != TestExecutionResult.Status.SUCCESSFUL) {
                incomplete = true;
            }
            return;
        }
        Long start = started.remove(test.getUniqueId());
        if (start == null) {
            incomplete = true;
            return;
        }
        Throwable failure = result.getThrowable().orElse(null);
        String status;
        if (result.getStatus() == TestExecutionResult.Status.SUCCESSFUL) {
            status = "passed";
        } else if (result.getStatus() == TestExecutionResult.Status.ABORTED) {
            status = "skipped";
        } else {
            status = failure instanceof AssertionError ? "failed" : "error";
        }
        record(test, status, (System.nanoTime() - start) / 1_000_000L, failure);
    }

    /**
     * 只接收可映射到 Java 方法的 JUnit Jupiter 节点，并在写入前限制记录宽度及数量。
     *
     * @param test 包含平台唯一标识和源码归属的测试节点
     * @param status 本轮执行结果
     * @param duration 本次调用耗时，单位为毫秒
     * @param failure 失败时用于定位源码行的异常，可为空
     */
    private void record(TestIdentifier test, String status, long duration, Throwable failure) {
        if (incomplete || writer == null) {
            return;
        }
        Object source = test.getSource().orElse(null);
        String id = test.getUniqueId();
        if (!(source instanceof MethodSource) || !id.startsWith("[engine:junit-jupiter]/")
                || id.length() > 2048 || count >= 100_000) {
            incomplete = true;
            return;
        }
        MethodSource method = (MethodSource) source;
        String owner = method.getClassName();
        String name = method.getMethodName();
        String identity = owner + name + id;
        if (identity.length() > 4096 || identity.chars().anyMatch(Character::isISOControl)) {
            incomplete = true;
            return;
        }
        // 异常消息可能包含测试输入。只记录失败类型和源码位置。
        String type = "";
        int line = 0;
        if (failure != null && !"skipped".equals(status)) {
            type = failure.getClass().getName();
            if (type.length() > 512 || type.chars().anyMatch(Character::isISOControl)) {
                incomplete = true;
                return;
            }
            for (StackTraceElement frame : failure.getStackTrace()) {
                if (frame.getClassName().equals(owner) && frame.getMethodName().equals(name)
                        && frame.getLineNumber() > 0) {
                    line = frame.getLineNumber();
                    break;
                }
            }
        }
        try {
            writer.write(owner + "\t" + name + "\t" + id + "\t" + status + "\t" + duration
                    + "\t" + line + "\t" + type + "\n");
            count++;
        } catch (IOException exception) {
            incomplete = true;
        }
    }

    /**
     * 只有所有已启动用例都已返回且计划完整时才写入计数。未完成的文件不能用于验证。
     *
     * @param plan 已结束的测试计划
     */
    @Override
    public synchronized void testPlanExecutionFinished(TestPlan plan) {
        if (writer == null) {
            return;
        }
        try (BufferedWriter output = writer) {
            if (!incomplete && started.isEmpty()) {
                output.write("end\t" + count + "\n");
            }
        } catch (IOException exception) {
            incomplete = true;
        } finally {
            writer = null;
        }
    }
}
