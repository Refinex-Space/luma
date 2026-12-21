package probe;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.ObjectMapper;
import org.springframework.context.support.GenericApplicationContext;
import org.springframework.core.MethodParameter;
import org.springframework.core.annotation.AnnotatedElementUtils;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.ResponseBody;
import org.springframework.web.method.HandlerMethod;
import sample.ConflictController;
import sample.ItemController;
import sample.ReportController;

import java.util.ArrayList;
import java.util.Collection;
import java.util.Comparator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.function.BiFunction;
import java.util.function.Function;
import java.util.function.Supplier;
import java.util.stream.Collectors;

/**
 * 对两个 Web 栈用相同的控制器集合取样，保留框架合并后的映射条件与参数元数据。
 *
 * @author refinex
 */
final class MappingProbe {
    /**
     * 限制调用方通过独立的上下文采集结果。
     */
    private MappingProbe() {
    }

    /**
     * 打印正常映射、手工新增的映射以及在第二个上下文注册重复映射时的异常。
     *
     * @param framework 标识当前进程所加载的 Web 栈
     * @param inspect 在指定上下文中注册映射并采集结果的框架适配器
     * @throws JsonProcessingException 采集结果无法编码为 JSON 时抛出
     * @throws IllegalStateException 重复映射未被拒绝或映射表发生意外变化时抛出
     */
    static void run(
            String framework,
            Function<GenericApplicationContext, Map<String, Object>> inspect
    ) throws JsonProcessingException {
        Map<String, Object> output = new LinkedHashMap<>();
        output.put("framework", framework);
        output.putAll(inspectControllers(inspect, false));

        try {
            inspectControllers(inspect, true);
        } catch (IllegalStateException conflict) {
            String message = conflict.getMessage();
            if (message == null || !message.startsWith("Ambiguous mapping")) {
                throw conflict;
            }
            Map<String, String> details = new LinkedHashMap<>();
            details.put("type", conflict.getClass().getName());
            details.put("message", message);
            output.put("conflict", details);
            System.out.println(new ObjectMapper().writeValueAsString(output));
            return;
        }
        throw new IllegalStateException("Duplicate mapping was accepted");
    }

    /**
     * 显式选择要注册的控制器，使负例无法污染正常上下文。
     *
     * @param inspect 读取当前上下文映射表的适配器
     * @param includeConflict 是否引入重复报表下载映射
     * @return 当前栈实际注册的静态映射与新增映射
     * @throws IllegalStateException 框架拒绝重复映射或注册结果不符合预期时抛出
     */
    private static Map<String, Object> inspectControllers(
            Function<GenericApplicationContext, Map<String, Object>> inspect,
            boolean includeConflict
    ) {
        try (GenericApplicationContext context = new GenericApplicationContext()) {
            context.registerBean("itemController", ItemController.class);
            context.registerBean("reportController", ReportController.class);
            if (includeConflict) {
                context.registerBean("conflictController", ConflictController.class);
            }
            context.refresh();
            return inspect.apply(context);
        }
    }

    /**
     * 以手工注册前后的真实映射表差集识别运行时路由。
     *
     * @param <T> 当前框架的请求映射键类型
     * @param registry 读取映射表的操作
     * @param register 向同一注册表添加运行时路由的操作
     * @param describe 将栈特有的映射条件转换为记录的操作
     * @return 包含初始映射与登记后新增映射的结果
     * @throws IllegalStateException 原始映射受到修改或存在无法识别的绑定时抛出
     */
    static <T> Map<String, Object> capture(
            Supplier<Map<T, HandlerMethod>> registry,
            Runnable register,
            BiFunction<T, HandlerMethod, Map<String, Object>> describe
    ) {
        Map<T, HandlerMethod> original = new LinkedHashMap<>(registry.get());
        register.run();
        Map<T, HandlerMethod> added = new LinkedHashMap<>(registry.get());
        if (!added.entrySet().containsAll(original.entrySet())) {
            throw new IllegalStateException("Runtime registration changed an existing route");
        }
        added.keySet().removeAll(original.keySet());

        Map<String, Object> output = new LinkedHashMap<>();
        output.put("mappings", records(original, describe));
        output.put("dynamic", records(added, describe));
        return output;
    }

    /**
     * 按控制器和方法排序，消除框架内部哈希表遍历顺序对对照文件的影响。
     *
     * @param <T> 当前框架的请求映射键类型
     * @param mappings 需要导出的处理器注册表快照
     * @param describe 从注册表条目提取请求条件的操作
     * @return 每个处理器方法一条的有序映射记录
     * @throws IllegalStateException 提取请求条件时发现无法识别的参数绑定时抛出
     */
    private static <T> List<Map<String, Object>> records(
            Map<T, HandlerMethod> mappings,
            BiFunction<T, HandlerMethod, Map<String, Object>> describe
    ) {
        List<Map<String, Object>> records = new ArrayList<>();
        mappings.forEach((info, handler) -> records.add(describe.apply(info, handler)));
        records.sort(Comparator.comparing(row -> row.get("controller") + "#" + row.get("method")));
        return records;
    }

    /**
     * 保存条件集合的全部成员，保留一项注解映射对应多个路径或动词的语义。
     *
     * @param handler 框架为控制器注册的方法
     * @param paths 合并类级前缀后的全部路径
     * @param methods HTTP 方法集合，空集合表示未限制方法
     * @param params 请求参数条件
     * @param headers 请求头条件
     * @param consumes 请求媒体类型条件
     * @param produces 响应媒体类型条件
     * @return 处理器、请求条件、参数绑定与响应体标记的快照
     * @throws IllegalStateException 处理器包含无法识别的参数绑定时抛出
     */
    static Map<String, Object> describe(
            HandlerMethod handler,
            Collection<?> paths,
            Collection<?> methods,
            Collection<?> params,
            Collection<?> headers,
            Collection<?> consumes,
            Collection<?> produces
    ) {
        Map<String, Object> record = new LinkedHashMap<>();
        record.put("controller", handler.getBeanType().getName());
        record.put("method", handler.getMethod().getName());
        record.put("paths", expressions(paths));
        record.put("methods", expressions(methods));
        record.put("params", expressions(params));
        record.put("headers", expressions(headers));
        record.put("consumes", expressions(consumes));
        record.put("produces", expressions(produces));
        record.put("parameters", parameters(handler));
        boolean responseBody = handler.hasMethodAnnotation(ResponseBody.class)
                || AnnotatedElementUtils.hasAnnotation(handler.getBeanType(), ResponseBody.class);
        record.put("responseBody", responseBody);
        return record;
    }

    /**
     * 使用框架对每个表达式的字符串表示，排序后便于跨进程比较。
     *
     * @param conditions 已由框架合并的同类条件
     * @return 按字典序排列的表达式列表
     */
    private static List<String> expressions(Collection<?> conditions) {
        return conditions.stream().map(Object::toString).sorted().collect(Collectors.toList());
    }

    /**
     * 通过处理器方法获取参数注解，以便同时观察接口继承和注解别名。
     *
     * @param handler 映射表中的处理器方法
     * @return 保留参数序号和必填标志的绑定列表，请求体没有外部名称
     * @throws IllegalStateException 夹具出现未定义绑定方式的参数时抛出
     */
    private static List<Map<String, Object>> parameters(HandlerMethod handler) {
        List<Map<String, Object>> result = new ArrayList<>();
        for (MethodParameter parameter : handler.getMethodParameters()) {
            PathVariable path = parameter.getParameterAnnotation(PathVariable.class);
            RequestParam query = parameter.getParameterAnnotation(RequestParam.class);
            RequestBody body = parameter.getParameterAnnotation(RequestBody.class);
            Map<String, Object> binding = new LinkedHashMap<>();
            binding.put("index", parameter.getParameterIndex());
            if (path != null) {
                binding.put("annotation", "PathVariable");
                binding.put("name", path.name());
                binding.put("required", path.required());
            } else if (query != null) {
                binding.put("annotation", "RequestParam");
                binding.put("name", query.name());
                binding.put("required", query.required());
            } else if (body != null) {
                binding.put("annotation", "RequestBody");
                binding.put("name", null);
                binding.put("required", body.required());
            } else {
                throw new IllegalStateException("No binding found for " + parameter);
            }
            result.add(binding);
        }
        return result;
    }
}
