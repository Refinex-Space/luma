package sample;

import org.springframework.core.annotation.AliasFor;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestMethod;

import java.lang.annotation.ElementType;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.lang.annotation.Target;

/**
 * 固定查询动词，允许应用模块通过自定义属性声明相对路径。
 *
 * @author refinex
 */
@Target(ElementType.METHOD)
@Retention(RetentionPolicy.RUNTIME)
@RequestMapping(method = RequestMethod.GET)
public @interface Lookup {
    /**
     * 将调用方设置的路径传递给 Spring 的映射注解。
     *
     * @return 相对路径，空数组表示仅沿用控制器路径
     */
    @AliasFor(annotation = RequestMapping.class, attribute = "path")
    String[] route() default {};
}
