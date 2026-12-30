package dev.luma.junit;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;

import org.junit.platform.engine.DiscoverySelector;
import org.junit.platform.engine.discovery.DiscoverySelectors;
import org.junit.platform.launcher.Launcher;
import org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder;
import org.junit.platform.launcher.core.LauncherFactory;

/**
 * 将本轮经过 IDE 复核的失败节点交给项目的 JUnit Platform，不按方法名扩大选择范围。
 *
 * @author refinex
 */
public final class LumaTestLauncher {
    /**
     * 独立测试进程只从静态入口启动。
     */
    private LumaTestLauncher() {
    }

    /**
     * 读取一次性选择清单。没有任何节点时拒绝执行，避免触发全量发现。
     *
     * @param arguments 唯一参数为临时目录中的节点清单路径
     * @throws IOException 无法完整读取本次选择时抛出
     * @throws IllegalArgumentException 缺少清单、没有有效选择或选择不属于 Jupiter 时抛出
     */
    public static void main(String[] arguments) throws IOException {
        if (arguments.length != 1 || Files.size(Paths.get(arguments[0])) > 4 * 1024 * 1024) {
            throw new IllegalArgumentException("Missing JUnit selection");
        }
        List<DiscoverySelector> selectors = new ArrayList<>();
        for (String id : Files.readAllLines(Paths.get(arguments[0]), StandardCharsets.UTF_8)) {
            if (!id.startsWith("[engine:junit-jupiter]/") || id.length() > 2048) {
                throw new IllegalArgumentException("Invalid JUnit selection");
            }
            selectors.add(DiscoverySelectors.selectUniqueId(id));
        }
        if (selectors.isEmpty()) {
            throw new IllegalArgumentException("Empty JUnit selection");
        }
        Launcher launcher = LauncherFactory.create();
        launcher.execute(
                LauncherDiscoveryRequestBuilder.request().selectors(selectors).build(),
                new LumaTestListener()
        );
    }
}
