import jdk.jfr.consumer.RecordedEvent;
import jdk.jfr.consumer.RecordingFile;

import java.io.IOException;
import java.io.RandomAccessFile;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.time.Instant;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Set;
import java.util.StringJoiner;
import java.util.TreeMap;

/**
 * 只读分析宿主放入私有目录的录制副本，只向宿主传回数值和固定标签。
 *
 * @author refinex
 */
public final class RecordingSummary {
    /**
     * 限制分组数量，同时避免把自定义事件名写到输出中。
     */
    private static final Set<String> VISIBLE_EVENTS = Set.of(
            "jdk.GarbageCollection",
            "jdk.GCHeapSummary",
            "jdk.GCPhasePause",
            "jdk.YoungGarbageCollection",
            "jdk.OldGarbageCollection",
            "jdk.G1HeapSummary",
            "jdk.ObjectAllocationSample",
            "jdk.ObjectAllocationInNewTLAB",
            "jdk.ObjectAllocationOutsideTLAB",
            "jdk.OldObjectSample",
            "jdk.CPULoad",
            "jdk.ThreadCPULoad",
            "jdk.ExecutionSample",
            "jdk.NativeMethodSample",
            "jdk.ThreadStart",
            "jdk.ThreadEnd",
            "jdk.ThreadAllocationStatistics",
            "jdk.JavaMonitorEnter",
            "jdk.JavaMonitorWait",
            "jdk.ThreadPark",
            "jdk.ThreadSleep",
            "jdk.ClassLoad",
            "jdk.ClassUnload",
            "jdk.Compilation",
            "jdk.DataLoss",
            "jdk.JavaExceptionThrow",
            "jdk.JavaErrorThrow",
            "jdk.SafepointBegin",
            "jdk.SafepointEnd",
            "jdk.FileRead",
            "jdk.FileWrite",
            "jdk.SocketRead",
            "jdk.SocketWrite"
    );

    /**
     * 按固定事件类型聚合，其他类型合并计数。
     */
    private final Map<String, Long> counts = new TreeMap<>();

    /**
     * 消费者返回的业务事件数量，不含 JFR 的元数据和检查点。
     */
    private long events;

    /**
     * 最早事件的开始时刻，空录制时为空。
     */
    private Instant first;

    /**
     * 最晚事件的结束时刻，空录制时为空。
     */
    private Instant last;

    /**
     * 仅累计明确记录的 GC 停顿时长，单位为纳秒。
     */
    private long pauses;

    /**
     * 最长单次 GC 停顿的纳秒数，缺少停顿字段时不显示。
     */
    private long longestPause = -1;

    /**
     * 已观察到的最大堆占用字节数。
     */
    private long peakHeap;

    /**
     * 录制可能跨多个线程缓冲区，按事件时间选择最新堆样本。
     */
    private Instant lastHeapSample;

    /**
     * 最新堆样本中的已用字节数。
     */
    private long lastHeap;

    /**
     * 每份录制独享一组计数器。
     */
    private RecordingSummary() {
    }

    /**
     * 先检查离线副本的块边界，避免 JDK 等待仍标为正在写入的块更新。
     *
     * @param path 已由宿主验证并隔离的文件
     * @throws IOException 文件为空、块不完整或读取失败时抛出
     */
    private static void checkChunks(Path path) throws IOException {
        try (RandomAccessFile file = new RandomAccessFile(path.toFile(), "r")) {
            long length = file.length();
            long offset = 0;
            do {
                file.seek(offset);
                if (length - offset < 68 || file.readInt() != 0x464c5200) {
                    throw new IOException("Invalid recording header");
                }
                file.seek(offset + 8);
                long size = file.readLong();
                long constantPool = file.readLong();
                long metadata = file.readLong();
                file.seek(offset + 40);
                long duration = file.readLong();
                file.seek(offset + 56);
                long ticksPerSecond = file.readLong();
                if (size <= 68 || size > length - offset || file.readByte() != 0
                        || duration < 0 || ticksPerSecond <= 0
                        || metadata < 68 || metadata >= size
                        || (constantPool != 0 && constantPool < 68) || constantPool >= size) {
                    throw new IOException("Incomplete recording");
                }
                offset += size;
            } while (offset < length);
        }
    }

    /**
     * 消费一个事件，只读取计数、时间和诊断数值，不保留事件对象。
     *
     * @param event JDK 消费者返回的当前事件
     * @throws ArithmeticException 停顿时间超出可表示范围时抛出
     */
    private void accept(RecordedEvent event) {
        String name = event.getEventType().getName();
        counts.merge(VISIBLE_EVENTS.contains(name) ? name : "Other", 1L, Long::sum);
        events++;
        Instant start = event.getStartTime();
        Instant end = event.getEndTime();
        if (first == null || start.isBefore(first)) {
            first = start;
        }
        if (last == null || end.isAfter(last)) {
            last = end;
        }
        if ("jdk.GarbageCollection".equals(name)
                && event.hasField("sumOfPauses") && event.hasField("longestPause")) {
            pauses = Math.addExact(pauses, event.getDuration("sumOfPauses").toNanos());
            longestPause = Math.max(longestPause, event.getDuration("longestPause").toNanos());
        } else if ("jdk.GCHeapSummary".equals(name) && event.hasField("heapUsed")) {
            long used = event.getLong("heapUsed");
            peakHeap = Math.max(peakHeap, used);
            if (lastHeapSample == null || !start.isBefore(lastHeapSample)) {
                lastHeapSample = start;
                lastHeap = used;
            }
        }
    }

    /**
     * 用固定 ASCII 标签和十进制整数构造一节结果，禁止传入任意文件文本。
     *
     * @param title 宿主识别的分节标题
     * @param values 固定标签及其汇总值
     * @return 可嵌入结果数组的 JSON 对象
     */
    private static String section(String title, Map<String, Long> values) {
        StringJoiner rows = new StringJoiner(",");
        values.forEach((label, value) -> rows.add(
                "{\"label\":\"" + label + "\",\"value\":\"" + value + "\"}"
        ));
        return "{\"title\":\"" + title + "\",\"rows\":[" + rows + "]}";
    }

    /**
     * 将确定的统计值组装为宿主协议，缺失的时长和内存字段保持缺失。
     *
     * @return 单份录制的完整 JSON 结果
     * @throws ArithmeticException 事件时间跨度超出可表示的毫秒数时抛出
     */
    private String summary() {
        Map<String, Long> overview = new LinkedHashMap<>();
        overview.put("Events", events);
        if (first != null) {
            overview.put("Event span (ms)", Duration.between(first, last).toMillis());
        }
        Map<String, Long> memory = new LinkedHashMap<>();
        memory.put("GC events", counts.getOrDefault("jdk.GarbageCollection", 0L));
        if (longestPause >= 0) {
            memory.put("GC pauses (ns)", pauses);
            memory.put("Longest GC pause (ns)", longestPause);
        }
        memory.put("Heap samples", counts.getOrDefault("jdk.GCHeapSummary", 0L));
        if (lastHeapSample != null) {
            memory.put("Peak heap used (bytes)", peakHeap);
            memory.put("Last heap used (bytes)", lastHeap);
        }
        StringJoiner sections = new StringJoiner(",");
        sections.add(section("Recording", overview));
        if (!counts.isEmpty()) {
            sections.add(section("Recording events", counts));
        }
        sections.add(section("GC and memory", memory));
        return "{\"sections\":[" + sections + "],\"omitted\":0}";
    }

    /**
     * 逐个读取录制事件，失败时只返回非零退出码，避免异常消息暴露路径或内容。
     *
     * @param arguments 宿主创建的私有录制副本路径
     */
    public static void main(String[] arguments) {
        try {
            Path path = Path.of(arguments[0]);
            checkChunks(path);
            RecordingSummary result = new RecordingSummary();
            try (RecordingFile recording = new RecordingFile(path)) {
                while (recording.hasMoreEvents()) {
                    result.accept(recording.readEvent());
                }
            }
            System.out.writeBytes(result.summary().getBytes(StandardCharsets.UTF_8));
        } catch (IOException | RuntimeException exception) {
            System.exit(2);
        }
    }
}
